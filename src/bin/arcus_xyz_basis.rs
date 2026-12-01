//! Dedicated `Arcus <-> Hyperliquid HIP-3 (xyz)` Basis Arbitrage Runner (`Step 1` & `Step 3`).
//!
//! Safety separation:
//!   - `--check <config.toml>`: offline TOML & venue topology check.
//!   - `--probe-public`: read-only public latency (`p50/p95/min` ms) & spread/depth/funding probe.
//!   - `--shadow <config.toml>`: zero-credential read-only shadow engine loop.
//!   - `--canary-preflight <config.toml> --env <env_file>`: read-only agent/account/journal check.
//!   - `--canary <config.toml> --env <env_file> --confirm-live-canary`: guarded small-notional live runner.

#[path = "arcus_xyz_basis/risk.rs"]
mod risk;
use aleph_tx::daily_loss::{DailyLossGuard, utc_day_now};
use aleph_tx::exchanges::arcus::{
    self, Account as ArcusAccount, ArcusInfo, ArcusSigner, ArcusTrading, HistoryWindow, LimitOrder,
    Market as ArcusMarket, Network as ArcusNetwork, OrderReceipt as ArcusOrderReceipt,
    Side as ArcusSide, TimeInForce as ArcusTif,
};
use aleph_tx::exchanges::hyperliquid::{
    self, ExecutionStatus as HlExecutionStatus, HyperliquidInfo, HyperliquidSigner,
    HyperliquidTrading, Network as HlNetwork, OrderAction, OrderWire, PerpMarket, PerpOrder,
    SharedNoncePool, TimeInForce as HlTif, aggregate_multi_dex_equity,
    aggregate_multi_dex_margin_used,
};
use aleph_tx::execution::{
    CancelLeaseSupervisor, DefensiveMode, DmsTrackStatus, ExecutionIntentKind, MonotonicNs,
    PreTradeRiskPipeline, RiskCheckInput, RiskVerdict, TrackLeaseRegistration, VenueId,
};
use aleph_tx::order_budget::{
    BudgetDecision, BudgetPool, DEFAULT_SHARED_QUOTA_CAPACITY, LinkedLimitWeightPair,
    MultiBucketOrderBudget, OrderIntentClass, SharedQuotaBacking, VenueOrderBudget,
    looks_like_rate_limit_error,
};
use aleph_tx::shm_book::{GenericShmBookFeed, ShmPairFeedConfig};
use aleph_tx::strategy::arcus_xyz_basis::{
    ArcusBookSnapshot, ArcusLegIntent, ArcusLegPnlTracker, ArcusSubmitOutcome, ArcusXyzBasisConfig,
    ArcusXyzBasisEngine, BasisAction, BasisExecutionMode, BasisJournal, BasisJournalEvent,
    HL_MIN_ORDER_NOTIONAL_USD, HlLegIntent, HlSubmitOutcome, ImplementationShortfallInput,
    ImplementationShortfallRecord, SequentialLeg2Decision, ShutdownDisposition,
    VenueOrderConstraints, VerifiedLegTerminal, classify_arcus_submit, classify_hl_submit,
    classify_shutdown, evaluate_arcus_xyz_topology_check, evaluate_hl_basis_tail_risk,
    evaluate_oracle_divergence_bps, liquidation_distance_bps, parse_hl_market_liquidation_px,
    parse_hl_market_position, plan_sequential_leg2, quantize_arcus_limit_price,
    quantize_hl_base_qty, quantize_shared_base_qty, validate_hl_market_preflight,
    verify_arcus_leg_terminal, verify_hl_leg_terminal,
};
use aleph_tx::strategy::oneleg::{
    BasisVenue, OneLegRecoveryDecision, OneLegRecoveryInput, OrphanImplementationShortfall,
    OrphanOutcome, evaluate_oneleg_recovery,
};
use aleph_tx::strategy::slow_band::CorporateActionGuard;
use aleph_tx::strategy::tail_risk::{AdlDeltaAction, TailRiskAction};
use aleph_tx::telemetry_sink::{HedgeFillRecord, SessionInfo, StrategySnapshot, TelemetrySink};
use aleph_tx::venues::{CapabilityAssetScope, audited_execution_capabilities};
use anyhow::{Context, Result, bail, ensure};
use ed25519_dalek::SigningKey;
use futures::FutureExt;
use risk::{
    EquityBasis, HardCapPolicy, MtmStopStore, PersistentHaltGate, compute_dynamic_max_notional_usd,
};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::env;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CRED_KEYS: &[&str] = &[
    "ARCUS_ACCOUNT_ADDRESS",
    "ARCUS_ACCOUNT_INDEX",
    "ARCUS_API_PRIVATE_KEY",
    "HYPERLIQUID_ACCOUNT_ADDRESS",
    "HYPERLIQUID_AGENT_PRIVATE_KEY",
    "HYPERLIQUID_VAULT_ADDRESS",
];

const RECONCILE_MAX_ATTEMPTS: usize = 5;
const RECONCILE_BASE_BACKOFF_MS: u64 = 200;
const MAX_CONSECUTIVE_POLL_ERRORS: u32 = 12;
const MAX_CONSECUTIVE_LEASE_RECOVERY_FAILURES: u32 = 3;
const MAX_CONSECUTIVE_RESIDUAL_REJECTS: u32 = 3;
const ARCUS_DMS_TRACK_ID: &str = "arcus_xyz_basis";

fn build_dms_supervisor(
    cfg: &ArcusXyzBasisConfig,
    handles: &LiveHandles,
    today_utc_day: i32,
) -> Result<CancelLeaseSupervisor> {
    let mut supervisor = CancelLeaseSupervisor::new(cfg.dms_max_daily_fires)?;
    supervisor.register_track(
        TrackLeaseRegistration {
            track_id: ARCUS_DMS_TRACK_ID.to_string(),
            venue_id: VenueId::ARCUS,
            account_index: handles.arc_account_index,
            market_id: Some(handles.arc_market.market_id),
            policy: cfg.dms_preset.policy(),
        },
        today_utc_day,
    )?;
    Ok(supervisor)
}

async fn renew_dms_lease(
    handles: &LiveHandles,
    supervisor: &mut CancelLeaseSupervisor,
    today_utc_day: i32,
) -> Result<()> {
    let wall_ns = unix_ms()?.saturating_mul(1_000_000);
    let sent_mono = Instant::now();
    let deadline_us =
        match supervisor.begin_renewal(ARCUS_DMS_TRACK_ID, wall_ns, sent_mono, today_utc_day) {
            Ok(d) => d,
            Err(err) => {
                let _ = supervisor.invalidate(ARCUS_DMS_TRACK_ID);
                return Err(err);
            }
        };
    match handles
        .arc_trading
        .schedule_cancel(Some(handles.arc_market.market_id), Some(deadline_us))
        .await
    {
        Ok(_receipt) => {
            if let Err(err) = supervisor.confirm_renewal(ARCUS_DMS_TRACK_ID, Instant::now()) {
                let _ = supervisor.invalidate(ARCUS_DMS_TRACK_ID);
                return Err(err);
            }
            Ok(())
        }
        Err(err) => {
            let _ = supervisor.invalidate(ARCUS_DMS_TRACK_ID);
            Err(err)
        }
    }
}

async fn disarm_dms_lease(
    handles: &LiveHandles,
    supervisor: &mut CancelLeaseSupervisor,
) -> Result<()> {
    let receipt = handles
        .arc_trading
        .schedule_cancel(Some(handles.arc_market.market_id), None)
        .await?;
    supervisor.confirm_disarm(ARCUS_DMS_TRACK_ID, receipt.market_id(), "disarmed")?;
    supervisor.verify_clean_shutdown()
}

fn is_fatal_verify_error(hl_submit: &HlSubmitOutcome, msg: &str) -> bool {
    matches!(hl_submit, HlSubmitOutcome::UnexpectedResting { .. })
        || [
            "disagrees",
            "still open",
            "unexpectedly rested",
            "malformed",
            "duplicate",
            "differs",
            "exceeded",
            "conflicting",
            "non-positive",
            "empty trade_id",
            "wrong market",
            "mismatch",
        ]
        .iter()
        .any(|kw| msg.contains(kw))
}

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Check {
        config: PathBuf,
    },
    ProbePublic {
        samples: usize,
        arcus_symbol: String,
        hl_dex: String,
        hl_coin: String,
    },
    Shadow {
        config: PathBuf,
        duration_secs: u64,
        env: Option<PathBuf>,
    },
    CanaryPreflight {
        config: PathBuf,
        env_path: PathBuf,
    },
    CanaryLive {
        config: PathBuf,
        env_path: PathBuf,
    },
    ManualUnlock {
        config: PathBuf,
        reason: String,
    },
}

fn parse_command(args: &[String]) -> Result<Command> {
    let usage = "Usage: arcus_xyz_basis --check <config.toml> | --probe-public [--samples N] [--arcus-symbol S] [--hl-dex D] [--hl-coin C] | --shadow <config.toml> [--duration-secs N] [--env <file>] | --canary-preflight <config.toml> --env <file> | --canary <config.toml> --env <file> --confirm-live-canary | --manual-unlock <config.toml> --reason <text>";
    let Some(first) = args.first().map(String::as_str) else {
        bail!("{usage}");
    };
    match first {
        "--check" => {
            ensure!(args.len() == 2, "{usage}");
            Ok(Command::Check {
                config: PathBuf::from(&args[1]),
            })
        }
        "--probe-public" => {
            let mut samples = 5_usize;
            let mut arcus_symbol = String::from("ANT-USD");
            let mut hl_dex = String::from("xyz");
            let mut hl_coin = String::from("xyz:ANT");
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--samples" => {
                        i += 1;
                        samples = args.get(i).context("missing --samples value")?.parse()?;
                        ensure!((1..=50).contains(&samples), "--samples must be in 1..=50");
                    }
                    "--arcus-symbol" => {
                        i += 1;
                        arcus_symbol = args.get(i).context("missing --arcus-symbol")?.clone();
                    }
                    "--hl-dex" => {
                        i += 1;
                        hl_dex = args.get(i).context("missing --hl-dex")?.clone();
                    }
                    "--hl-coin" => {
                        i += 1;
                        hl_coin = args.get(i).context("missing --hl-coin")?.clone();
                    }
                    other => bail!("unknown flag {other}\n{usage}"),
                }
                i += 1;
            }
            Ok(Command::ProbePublic {
                samples,
                arcus_symbol,
                hl_dex,
                hl_coin,
            })
        }
        "--shadow" => {
            ensure!(args.len() >= 2, "{usage}");
            let config = PathBuf::from(&args[1]);
            let mut duration_secs = 0_u64;
            let mut env: Option<PathBuf> = None;
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--duration-secs" => {
                        i += 1;
                        duration_secs = args
                            .get(i)
                            .context("missing --duration-secs value")?
                            .parse()?;
                    }
                    "--env" => {
                        i += 1;
                        env = Some(PathBuf::from(args.get(i).context("missing --env path")?));
                    }
                    other => bail!("unknown flag {other}\n{usage}"),
                }
                i += 1;
            }
            Ok(Command::Shadow {
                config,
                duration_secs,
                env,
            })
        }
        "--canary-preflight" | "--canary" => {
            let is_live = first == "--canary";
            ensure!(args.len() >= 2, "{usage}");
            let config = PathBuf::from(&args[1]);
            let mut env_path: Option<PathBuf> = None;
            let mut confirm_live = false;
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--env" => {
                        i += 1;
                        env_path = Some(PathBuf::from(args.get(i).context("missing --env path")?));
                    }
                    "--confirm-live-canary" => confirm_live = true,
                    other => bail!("unknown flag {other}\n{usage}"),
                }
                i += 1;
            }
            let env_path = env_path.context("--env <file> is required")?;
            if is_live {
                ensure!(
                    confirm_live,
                    "--canary requires explicit --confirm-live-canary authorization flag"
                );
                Ok(Command::CanaryLive { config, env_path })
            } else {
                Ok(Command::CanaryPreflight { config, env_path })
            }
        }
        "--manual-unlock" => {
            ensure!(args.len() >= 2, "{usage}");
            let config = PathBuf::from(&args[1]);
            let mut reason: Option<String> = None;
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--reason" => {
                        i += 1;
                        reason = Some(args.get(i).context("missing --reason text")?.clone());
                    }
                    other => bail!("unknown flag {other}\n{usage}"),
                }
                i += 1;
            }
            let reason = reason
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .context("--reason <non-empty text> is required for --manual-unlock")?;
            Ok(Command::ManualUnlock { config, reason })
        }
        _ => bail!("{usage}"),
    }
}

fn load_config(path: &Path) -> Result<ArcusXyzBasisConfig> {
    let raw =
        fs::read_to_string(path).with_context(|| format!("read config {}", path.display()))?;
    let cfg: ArcusXyzBasisConfig =
        toml::from_str(&raw).with_context(|| format!("parse TOML {}", path.display()))?;
    cfg.validate()?;
    Ok(cfg)
}

fn parse_networks(network: &str) -> Result<(ArcusNetwork, HlNetwork)> {
    match network {
        "mainnet" => Ok((ArcusNetwork::Mainnet, HlNetwork::Mainnet)),
        "testnet" => Ok((ArcusNetwork::Testnet, HlNetwork::Testnet)),
        other => bail!("unsupported network {other}"),
    }
}

fn unix_ms() -> Result<u64> {
    Ok(u64::try_from(
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
    )?)
}

fn to_arcus_snapshot(book: &arcus::Book, receipt_ms: u64) -> Result<ArcusBookSnapshot> {
    let bid = book.best_bid.as_ref().context("Arcus missing best_bid")?;
    let ask = book.best_ask.as_ref().context("Arcus missing best_ask")?;
    Ok(ArcusBookSnapshot {
        source_ms: book.timestamp / 1_000,
        receipt_ms,
        bid_px: bid.price,
        bid_sz: bid.size,
        ask_px: ask.price,
        ask_sz: ask.size,
    })
}

fn latency_stats_ms(mut samples: Vec<f64>) -> (f64, f64, f64) {
    samples.sort_by(|a, b| a.total_cmp(b));
    let n = samples.len();
    let min = samples[0];
    let p50 = samples[n / 2];
    let p95 = samples[((n as f64) * 0.95).ceil().min(n as f64) as usize - 1];
    (min, p50, p95)
}

fn run_check(config_path: &Path) -> Result<()> {
    let cfg = load_config(config_path)?;
    let caps = audited_execution_capabilities();
    let arc_cap = caps
        .iter()
        .find(|c| {
            c.venue_id == "arcus"
                && c.tier == "level_0"
                && c.asset_scope == CapabilityAssetScope::Equity
        })
        .context("missing audited Arcus Equity level_0 capability")?;
    let hl_cap = caps
        .iter()
        .find(|c| c.venue_id == "hyperliquid" && c.tier == "base")
        .context("missing audited Hyperliquid base capability")?;
    let check_now_ms = unix_ms()?;
    let topology_eval =
        evaluate_arcus_xyz_topology_check(arc_cap, hl_cap, true, check_now_ms, &cfg.tail_risk)?;
    let corporate_action_guard = cfg.corporate_actions.build_static_guard(&cfg.arcus_symbol);
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "status": "Configuration OK",
            "network": cfg.network,
            "arcus_symbol": cfg.arcus_symbol,
            "hl_dex": cfg.hl_dex,
            "hl_coin": cfg.hl_coin,
            "dry_run": cfg.dry_run,
            "entry_bp": cfg.entry_bp,
            "max_entry_bp": cfg.max_entry_bp,
            "persist_ms": cfg.persist_ms,
            "clip_usd": cfg.clip_usd,
            "max_notional_usd": cfg.max_notional_usd,
            "canary_max_order_usd": cfg.canary_max_order_usd,
            "canary_max_total_notional_usd": cfg.canary_max_total_notional_usd,
            "require_hl_growth_mode": cfg.effective_require_hl_growth_mode(),
            "max_hl_deployer_fee_scale": cfg.max_hl_deployer_fee_scale,
            "max_oracle_divergence_bps": cfg.max_oracle_divergence_bps,
            "order_budget": cfg.order_budget,
            "tail_risk": cfg.tail_risk,
            "adl_delta_breaker": cfg.adl_delta_breaker,
            "kalman_basis": cfg.kalman_basis,
            "shm_book_feed": cfg.shm_book_feed,
            "corporate_actions": cfg.corporate_actions,
            "corporate_action_guard": corporate_action_guard,
            "arcus_entry_fee_bps": cfg.arcus_entry_fee_bps,
            "arcus_exit_fee_bps": cfg.arcus_exit_fee_bps,
            "hl_entry_fee_bps": cfg.hl_entry_fee_bps,
            "hl_exit_fee_bps": cfg.hl_exit_fee_bps,
            "total_roundtrip_fee_bps": cfg.total_roundtrip_fee_bps(),
            "fee_rebate_bps": cfg.fee_rebate_bps,
            "cross_stablecoin_pair": "USDG/USDC",
            "execution_mode": cfg.execution_mode,
            "shared_quota": cfg.shared_quota,
            "dms_preset": cfg.dms_preset,
            "dms_max_daily_fires": cfg.dms_max_daily_fires,
            "wave2_primitives": {
                "journal": "ExecutionJournal",
                "risk_pipeline": "PreTradeRiskPipeline",
                "dms": "CancelLeaseSupervisor",
                "order_budget": "MultiBucketOrderBudget",
            },
            "topology": topology_eval.topology,
        }))?
    );
    Ok(())
}

fn corporate_action_http_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("AlephTX/Arcus")
        .build()?)
}

fn parse_corp_action_ts_ms(value: &serde_json::Value) -> Option<i64> {
    if let Some(ms) = value.as_i64() {
        return Some(ms);
    }
    if let Some(ms) = value.as_u64().and_then(|v| i64::try_from(v).ok()) {
        return Some(ms);
    }
    let s = value.as_str()?.trim();
    if let Ok(ms) = s.parse::<i64>() {
        return Some(ms);
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp_millis());
    }
    if let Some(prefix) = s.get(..10)
        && let Ok(d) = chrono::NaiveDate::parse_from_str(prefix, "%Y-%m-%d")
        && let Some(ndt) = d.and_hms_opt(0, 0, 0)
    {
        return Some(
            chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(ndt, chrono::Utc)
                .timestamp_millis(),
        );
    }
    None
}

fn parse_corp_action_ex_date(value: &serde_json::Value) -> Option<chrono::NaiveDate> {
    let s = value.as_str()?.trim();
    let prefix = s.get(..10).unwrap_or(s);
    chrono::NaiveDate::parse_from_str(prefix, "%Y-%m-%d").ok()
}

fn symbol_matches_arcus(candidate: &str, arcus_symbol: &str) -> bool {
    let cand = candidate.trim();
    let target = arcus_symbol.trim();
    if cand.is_empty() || target.is_empty() {
        return false;
    }
    if cand.eq_ignore_ascii_case(target) {
        return true;
    }
    let cand_base = cand.split(['-', '/']).next().unwrap_or(cand);
    let target_base = target.split(['-', '/']).next().unwrap_or(target);
    cand_base.eq_ignore_ascii_case(target_base)
}

fn parse_arcus_corporate_actions(
    body: &str,
    arcus_symbol: &str,
    close_hour_utc: u32,
    close_minute_utc: u32,
    fallback_announced_ms: i64,
) -> Result<Option<CorporateActionGuard>> {
    let root: serde_json::Value =
        serde_json::from_str(body).context("parse Arcus /v1/corporateActions JSON")?;
    let items = if let Some(arr) = root.as_array() {
        arr
    } else if let Some(arr) = root.get("corporateActions").and_then(|v| v.as_array()) {
        arr
    } else if let Some(arr) = root.get("actions").and_then(|v| v.as_array()) {
        arr
    } else if let Some(arr) = root.get("data").and_then(|v| v.as_array()) {
        arr
    } else {
        bail!("Arcus /v1/corporateActions response missing array payload");
    };

    let mut earliest: Option<CorporateActionGuard> = None;
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        if let Some(status) = obj.get("status").and_then(|v| v.as_str())
            && matches!(
                status.trim().to_ascii_uppercase().as_str(),
                "CANCELLED" | "CANCELED" | "COMPLETED" | "SETTLED" | "EXPIRED"
            )
        {
            continue;
        }
        let matched_sym = [
            "symbol",
            "market",
            "marketDisplayName",
            "ticker",
            "baseAsset",
        ]
        .into_iter()
        .filter_map(|k| obj.get(k).and_then(|v| v.as_str()))
        .any(|s| symbol_matches_arcus(s, arcus_symbol));
        if !matched_sym {
            continue;
        }
        let announced_at_ms = [
            "announcedAtMs",
            "announced_at_ms",
            "announcedAt",
            "announced_at",
            "announcementDate",
        ]
        .into_iter()
        .filter_map(|k| obj.get(k).and_then(parse_corp_action_ts_ms))
        .next()
        .unwrap_or(fallback_announced_ms);
        let action_kind = ["kind", "type", "actionType", "corporateActionType"]
            .into_iter()
            .filter_map(|k| obj.get(k).and_then(|v| v.as_str()))
            .map(str::trim)
            .find(|s| !s.is_empty())
            .unwrap_or("split")
            .to_ascii_lowercase();

        let guard = if let Some(force_flat_at_ms) =
            ["forceFlatAtMs", "cutoffAtMs", "force_flat_at_ms"]
                .into_iter()
                .filter_map(|k| obj.get(k).and_then(parse_corp_action_ts_ms))
                .next()
        {
            Some(CorporateActionGuard {
                symbol: arcus_symbol.to_string(),
                action_kind,
                announced_at_ms,
                force_flat_at_ms,
            })
        } else {
            let ex_date = [
                "exDate",
                "ex_date",
                "effectiveDate",
                "effective_date",
                "cutoffDate",
            ]
            .into_iter()
            .filter_map(|k| obj.get(k).and_then(parse_corp_action_ex_date))
            .next();
            ex_date.and_then(|d| {
                CorporateActionGuard::split_for_ex_date(
                    arcus_symbol,
                    announced_at_ms,
                    d,
                    close_hour_utc,
                    close_minute_utc,
                )
                .map(|mut g| {
                    g.action_kind = action_kind;
                    g
                })
            })
        };

        if let Some(g) = guard {
            let replace = earliest
                .as_ref()
                .is_none_or(|cur| g.force_flat_at_ms < cur.force_flat_at_ms);
            if replace {
                earliest = Some(g);
            }
        }
    }
    Ok(earliest)
}

fn select_earlier_corporate_action(
    a: Option<CorporateActionGuard>,
    b: Option<CorporateActionGuard>,
) -> Option<CorporateActionGuard> {
    match (a, b) {
        (Some(x), Some(y)) => {
            if x.force_flat_at_ms <= y.force_flat_at_ms {
                Some(x)
            } else {
                Some(y)
            }
        }
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

struct CorporateActionTracker {
    client: reqwest::Client,
    base_url: String,
    last_poll_ms: Option<i64>,
    cached_guard: Option<CorporateActionGuard>,
}

impl CorporateActionTracker {
    fn new(
        client: reqwest::Client,
        base_url: impl Into<String>,
        cfg: &ArcusXyzBasisConfig,
    ) -> Self {
        let static_guard = cfg.corporate_actions.build_static_guard(&cfg.arcus_symbol);
        Self {
            client,
            base_url: base_url.into(),
            last_poll_ms: None,
            cached_guard: static_guard,
        }
    }

    async fn poll_once(
        &mut self,
        cfg: &ArcusXyzBasisConfig,
        engine: &mut ArcusXyzBasisEngine,
        now_ms: i64,
    ) -> Result<Option<CorporateActionGuard>> {
        self.last_poll_ms = Some(now_ms);
        let static_guard = cfg.corporate_actions.build_static_guard(&cfg.arcus_symbol);
        if !cfg.corporate_actions.enabled {
            self.cached_guard = static_guard.clone();
            engine.set_corporate_action(static_guard.clone());
            return Ok(static_guard);
        }
        let url = format!(
            "{}/v1/corporateActions",
            self.base_url.trim_end_matches('/')
        );
        let res = self.client.get(&url).send().await;
        match res {
            Ok(resp) => {
                let status = resp.status();
                if !status.is_success() {
                    let err = anyhow::anyhow!(
                        "Arcus GET /v1/corporateActions returned HTTP {}",
                        status.as_u16()
                    );
                    if cfg.corporate_actions.fail_closed_on_fetch_error {
                        return Err(err);
                    }
                    let merged =
                        select_earlier_corporate_action(self.cached_guard.clone(), static_guard);
                    engine.set_corporate_action(merged.clone());
                    return Err(err);
                }
                let body = resp
                    .text()
                    .await
                    .context("read Arcus /v1/corporateActions body")?;
                let remote_guard = parse_arcus_corporate_actions(
                    &body,
                    &cfg.arcus_symbol,
                    cfg.corporate_actions.close_hour_utc,
                    cfg.corporate_actions.close_minute_utc,
                    now_ms,
                )?;
                let merged = select_earlier_corporate_action(remote_guard, static_guard);
                self.cached_guard = merged.clone();
                engine.set_corporate_action(merged.clone());
                Ok(merged)
            }
            Err(e) => {
                let err = anyhow::Error::new(e).context("request Arcus /v1/corporateActions");
                if cfg.corporate_actions.fail_closed_on_fetch_error {
                    return Err(err);
                }
                let merged =
                    select_earlier_corporate_action(self.cached_guard.clone(), static_guard);
                engine.set_corporate_action(merged.clone());
                Err(err)
            }
        }
    }

    async fn refresh_if_due(
        &mut self,
        cfg: &ArcusXyzBasisConfig,
        engine: &mut ArcusXyzBasisEngine,
        now_ms: i64,
    ) -> Result<Option<CorporateActionGuard>> {
        let due = self.last_poll_ms.is_none_or(|prev| {
            now_ms.saturating_sub(prev)
                >= i64::try_from(cfg.corporate_actions.poll_interval_ms).unwrap_or(i64::MAX)
        });
        if !due {
            return Ok(self.cached_guard.clone());
        }
        self.poll_once(cfg, engine, now_ms).await
    }
}

async fn run_probe_public(
    samples: usize,
    arcus_symbol: &str,
    hl_dex: &str,
    hl_coin: &str,
) -> Result<()> {
    let arc_info = ArcusInfo::new(ArcusNetwork::Mainnet)?;
    let hl_info = HyperliquidInfo::new(HlNetwork::Mainnet)?;

    // Warm HTTP connections first so measured RTT reflects steady keep-alive REST latency.
    let _ = hl_info.warm_http().await;
    let arc_markets = arc_info.markets().await?;
    let arc_market = arc_markets
        .iter()
        .find(|m| m.market_display_name.eq_ignore_ascii_case(arcus_symbol))
        .with_context(|| format!("unknown Arcus market {arcus_symbol}"))?;
    let hl_markets = hl_info
        .perpetual_markets((!hl_dex.is_empty()).then_some(hl_dex))
        .await?;
    let hl_market = hl_markets
        .iter()
        .find(|m| m.asset.name == hl_coin)
        .with_context(|| format!("unknown HL market {hl_coin}"))?;

    let mut arc_rtts = Vec::with_capacity(samples);
    let mut hl_rtts = Vec::with_capacity(samples);
    let mut last_arc: Option<arcus::Book> = None;
    let mut last_hl: Option<hyperliquid::ValidatedBook> = None;

    for _ in 0..samples {
        let t0 = Instant::now();
        last_arc = Some(arc_info.bbo(&arc_market.market_display_name).await?);
        arc_rtts.push(t0.elapsed().as_secs_f64() * 1_000.0);

        let t1 = Instant::now();
        last_hl = Some(hl_info.l2_book(hl_coin).await?);
        hl_rtts.push(t1.elapsed().as_secs_f64() * 1_000.0);
    }

    let arc = last_arc.context("no Arcus sample")?;
    let hl = last_hl.context("no HL sample")?;
    let arc_snap = to_arcus_snapshot(&arc, unix_ms()?)?;
    let ab = arc_snap.bid_px.to_f64().unwrap_or(0.0);
    let aa = arc_snap.ask_px.to_f64().unwrap_or(0.0);
    let xb = hl.bbo.bid.to_f64().unwrap_or(0.0);
    let xa = hl.bbo.ask.to_f64().unwrap_or(0.0);
    let arc_l1_usd = 0.5
        * (ab * arc_snap.bid_sz.to_f64().unwrap_or(0.0)
            + aa * arc_snap.ask_sz.to_f64().unwrap_or(0.0));
    let hl_l1_usd = 0.5
        * (xb * hl.bbo.bid_size.to_f64().unwrap_or(0.0)
            + xa * hl.bbo.ask_size.to_f64().unwrap_or(0.0));

    let (arc_min, arc_p50, arc_p95) = latency_stats_ms(arc_rtts);
    let (hl_min, hl_p50, hl_p95) = latency_stats_ms(hl_rtts);

    let taker_buy_arc_bp = (xb / aa - 1.0) * 1e4;
    let taker_sell_arc_bp = (ab / xa - 1.0) * 1e4;
    let hl_l3_bid_usd: f64 = hl
        .bids
        .iter()
        .take(3)
        .filter_map(|(p, s)| Some(p.to_f64()? * s.to_f64()?))
        .sum();
    let hl_l3_ask_usd: f64 = hl
        .asks
        .iter()
        .take(3)
        .filter_map(|(p, s)| Some(p.to_f64()? * s.to_f64()?))
        .sum();

    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "probe": "arcus_xyz_basis_public_read_only",
            "samples": samples,
            "arcus": {
                "symbol": arc_market.market_display_name,
                "market_id": arc_market.market_id,
                "status": arc_market.status,
                "tick_size": arc_market.tick_size.to_string(),
                "step_size": arc_market.step_size.to_string(),
                "min_order_notional": arc_market.min_order_notional.to_string(),
                "bid": arc_snap.bid_px.to_string(),
                "ask": arc_snap.ask_px.to_string(),
                "avg_l1_depth_usd": (arc_l1_usd * 100.0).round() / 100.0,
                "rtt_ms": {
                    "min": (arc_min * 10.0).round() / 10.0,
                    "p50": (arc_p50 * 10.0).round() / 10.0,
                    "p95": (arc_p95 * 10.0).round() / 10.0,
                },
            },
            "hyperliquid": {
                "coin": hl_market.asset.name,
                "asset_id": hl_market.asset_id,
                "sz_decimals": hl_market.asset.sz_decimals,
                "growth_mode": hl_market.asset.growth_mode,
                "deployer_fee_scale": hl_market.asset.deployer_fee_scale,
                "hourly_funding": hl_market.hourly_funding.to_string(),
                "bid": hl.bbo.bid.to_string(),
                "ask": hl.bbo.ask.to_string(),
                "avg_l1_depth_usd": (hl_l1_usd * 100.0).round() / 100.0,
                "l3_bid_depth_usd": (hl_l3_bid_usd * 100.0).round() / 100.0,
                "l3_ask_depth_usd": (hl_l3_ask_usd * 100.0).round() / 100.0,
                "rtt_ms": {
                    "min": (hl_min * 10.0).round() / 10.0,
                    "p50": (hl_p50 * 10.0).round() / 10.0,
                    "p95": (hl_p95 * 10.0).round() / 10.0,
                },
            },
            "basis_bps": {
                "taker_buy_arc_sell_xyz": (taker_buy_arc_bp * 100.0).round() / 100.0,
                "taker_sell_arc_buy_xyz": (taker_sell_arc_bp * 100.0).round() / 100.0,
            }
        }))?
    );
    Ok(())
}

#[derive(Default)]
struct StopLatch {
    requested: std::sync::Arc<std::sync::atomic::AtomicBool>,
    #[cfg(unix)]
    handlers: Vec<signal_hook_registry::SigId>,
}

impl StopLatch {
    fn install() -> Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::SignalKind;
            let mut latch = Self::default();
            for kind in [SignalKind::interrupt(), SignalKind::terminate()] {
                let requested = latch.requested.clone();
                // The handler only sets a lock-free flag. Admission observes the
                // flag even if the runtime has not serviced its signal pipe.
                let id = unsafe {
                    signal_hook_registry::register(kind.as_raw_value(), move || {
                        requested.store(true, std::sync::atomic::Ordering::SeqCst);
                    })
                }?;
                latch.handlers.push(id);
            }
            Ok(latch)
        }
        #[cfg(not(unix))]
        {
            Ok(Self::default())
        }
    }
    fn requested(&self) -> bool {
        self.requested.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[cfg(unix)]
impl Drop for StopLatch {
    fn drop(&mut self) {
        for id in self.handlers.drain(..) {
            signal_hook_registry::unregister(id);
        }
    }
}

fn registered_shutdown() -> Result<impl Future<Output = &'static str>> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate())?;
        let mut interrupt = signal(SignalKind::interrupt())?;
        Ok(async move {
            tokio::select! {
                _ = interrupt.recv() => "SIGINT",
                _ = term.recv() => "SIGTERM",
            }
        })
    }
    #[cfg(not(unix))]
    {
        Ok(async {
            let _ = tokio::signal::ctrl_c().await;
            "SIGINT"
        })
    }
}

fn resolve_hl_trading_account(
    master_account: &str,
    vault_address: Option<&str>,
) -> (Option<String>, String) {
    let master = master_account.trim().to_owned();
    let vault = vault_address
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    let trading = vault.clone().unwrap_or_else(|| master.clone());
    (vault, trading)
}

async fn retry_with_backoff<T, F, Fut>(
    max_attempts: usize,
    base_backoff_ms: u64,
    mut op: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let attempts = max_attempts.max(1);
    for attempt in 0..attempts {
        match op().await {
            Ok(val) => return Ok(val),
            Err(_err) if attempt + 1 < attempts => {
                let shift = u32::try_from(attempt.min(5)).unwrap_or(5);
                let delay_ms = base_backoff_ms.saturating_mul(1_u64 << shift);
                if delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!("attempts >= 1 guarantees loop returns")
}

fn build_xyz_hedge_fill_record(
    client_order_id: String,
    xyz_delta: Decimal,
    avg_price: Option<Decimal>,
    limit_price: Decimal,
    position_after: Decimal,
    fee_rate: f64,
) -> Option<HedgeFillRecord> {
    if xyz_delta == Decimal::ZERO || client_order_id.is_empty() {
        return None;
    }
    let side = if xyz_delta > Decimal::ZERO {
        "buy"
    } else {
        "sell"
    };
    let size = xyz_delta
        .abs()
        .to_f64()
        .filter(|v| v.is_finite() && *v > 0.0)?;
    let (chosen_price, price_source) = match avg_price.filter(|p| *p > Decimal::ZERO) {
        Some(fill_px) => (fill_px, "fill"),
        None => (limit_price, "limit"),
    };
    let price = chosen_price
        .to_f64()
        .filter(|v| v.is_finite() && *v > 0.0)?;
    let pos_after = position_after.to_f64().filter(|v| v.is_finite())?;
    let fee = if fee_rate.is_finite() && fee_rate >= 0.0 {
        size * price * fee_rate
    } else {
        0.0
    };
    Some(HedgeFillRecord {
        venue: "hyperliquid_xyz",
        client_order_id,
        side,
        size,
        price,
        price_source,
        fee,
        fee_source: "configured_rate",
        position_after: pos_after,
    })
}

/// Stateful shadow execution & risk-accounting state (persists `DailyLossGuard`,
/// simulates fills with real 4-leg fee rates, enforces real cancel-lease state, and
/// tracks periodic read-only live-position drift).
fn append_path_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut out = path.as_os_str().to_owned();
    out.push(suffix);
    PathBuf::from(out)
}

/// Isolate `--shadow` daily-loss persistence from live canary state and lock files.
fn shadow_daily_loss_state_path(live_path: &Path) -> PathBuf {
    append_path_suffix(live_path, ".shadow")
}

/// Derive a persistent sticky halt sibling when `halt_state_path` is unset in config.
fn effective_halt_state_path(cfg: &ArcusXyzBasisConfig) -> PathBuf {
    cfg.halt_state_path
        .clone()
        .unwrap_or_else(|| append_path_suffix(&cfg.daily_loss_state_path, ".halt.json"))
}

struct ShadowRunnerState {
    cfg: ArcusXyzBasisConfig,
    _guard_lock: fs::File,
    engine: ArcusXyzBasisEngine,
    daily_loss: DailyLossGuard,
    arc_pnl: ArcusLegPnlTracker,
    hl_pnl: ArcusLegPnlTracker,
    sim_inv_arc: Decimal,
    sim_inv_xyz: Decimal,
    last_reconcile_ms: u64,
    simulated_fills: u64,
    reconcile_drifts: u64,
    last_is_record: Option<ImplementationShortfallRecord>,
}

#[derive(Debug, Clone)]
struct ShadowLiveDrift {
    sim_arc: Decimal,
    live_arc: Decimal,
    sim_hl: Decimal,
    live_hl: Decimal,
}

impl ShadowRunnerState {
    fn open_with_constraints(
        cfg: ArcusXyzBasisConfig,
        constraints: VenueOrderConstraints,
    ) -> Result<Self> {
        if let Some(ref cap_path) = cfg.hard_cap_file_path {
            let cap = HardCapPolicy::load_readonly(cap_path)?;
            ensure!(
                cfg.canary_max_order_usd <= cap.max_order_usd
                    && cfg.canary_max_total_notional_usd <= cap.max_total_notional_usd,
                "shadow profile exceeds read-only 0444 hard cap"
            );
        }
        let mut engine = ArcusXyzBasisEngine::new(cfg.clone())?;
        engine.set_constraints(constraints);
        let dyn_cap = update_dynamic_equity_cap(
            &mut engine,
            &cfg,
            cfg.allocated_capital_usd * 0.5,
            cfg.allocated_capital_usd * 0.5,
        );
        let _ = dyn_cap;
        let shadow_daily_loss_path = shadow_daily_loss_state_path(&cfg.daily_loss_state_path);
        let shadow_lock_path = append_path_suffix(&shadow_daily_loss_path, ".lock");
        let _guard_lock = aleph_tx::strategy::arcus_xyz_basis::lock_state_file(&shadow_lock_path)?;
        let daily_loss = DailyLossGuard::open(
            Some(shadow_daily_loss_path),
            cfg.daily_loss_limit_pct,
            cfg.allocated_capital_usd,
            utc_day_now(),
        )?;
        Ok(Self {
            cfg,
            _guard_lock,
            engine,
            daily_loss,
            arc_pnl: ArcusLegPnlTracker::new(Decimal::ZERO, None),
            hl_pnl: ArcusLegPnlTracker::new(Decimal::ZERO, None),
            sim_inv_arc: Decimal::ZERO,
            sim_inv_xyz: Decimal::ZERO,
            last_reconcile_ms: 0,
            simulated_fills: 0,
            reconcile_drifts: 0,
            last_is_record: None,
        })
    }

    fn open(
        cfg: ArcusXyzBasisConfig,
        arc_market: &aleph_tx::exchanges::arcus::Market,
        hl_asset: &aleph_tx::exchanges::hyperliquid::PerpAsset,
    ) -> Result<Self> {
        let constraints = VenueOrderConstraints::from_markets(arc_market, hl_asset)?;
        Self::open_with_constraints(cfg, constraints)
    }

    fn shadow_equity_usd(&self, arc_mid: Decimal, hl_mid: Decimal) -> Result<f64> {
        let a = self
            .arc_pnl
            .estimated_total_pnl_usd(arc_mid.to_f64().unwrap_or(0.0))
            .unwrap_or(0.0);
        let h = self
            .hl_pnl
            .estimated_total_pnl_usd(hl_mid.to_f64().unwrap_or(0.0))
            .unwrap_or(0.0);
        Ok(self.cfg.allocated_capital_usd + a + h)
    }

    fn step(
        &mut self,
        eval_now_ms: u64,
        arc_rx_ms: u64,
        hl_rx_ms: u64,
        arc_snap: &ArcusBookSnapshot,
        hl_book: &hyperliquid::ValidatedBook,
        lease_verified: bool,
    ) -> Result<BasisAction> {
        // Never hardcode `cancel_lease_ok = true`: require verified lease whenever configured.
        let effective_lease_ok = !self.cfg.require_arcus_cancel_lease || lease_verified;
        let action = self.engine.on_books(
            eval_now_ms,
            arc_snap,
            hl_book,
            hl_rx_ms,
            &self.daily_loss,
            effective_lease_ok,
        );
        let arc_mid = (arc_snap.bid_px + arc_snap.ask_px) / Decimal::TWO;
        let hl_mid = (hl_book.bbo.bid + hl_book.bbo.ask) / Decimal::TWO;

        match action.clone() {
            BasisAction::Hold { .. } => {}
            BasisAction::EnterPairIoc {
                direction_arcus_buy,
                qty,
                arcus_limit_px,
                xyz_limit_px,
                ..
            }
            | BasisAction::ExitPairIoc {
                direction_arcus_buy,
                qty,
                arcus_limit_px,
                xyz_limit_px,
                ..
            } => {
                let is_exit = matches!(action, BasisAction::ExitPairIoc { .. });
                let arc_avail = if direction_arcus_buy {
                    arc_snap.ask_sz
                } else {
                    arc_snap.bid_sz
                };
                let hl_avail = if direction_arcus_buy {
                    hl_book.bbo.bid_size
                } else {
                    hl_book.bbo.ask_size
                };
                let arc_px = if direction_arcus_buy {
                    arc_snap.ask_px.min(arcus_limit_px)
                } else {
                    arc_snap.bid_px.max(arcus_limit_px)
                };
                let hl_px = if !direction_arcus_buy {
                    hl_book.bbo.ask.min(xyz_limit_px)
                } else {
                    hl_book.bbo.bid.max(xyz_limit_px)
                };
                let leg_plan = self.engine.select_leg_plan(direction_arcus_buy);
                match self.cfg.execution_mode {
                    BasisExecutionMode::Concurrent => {
                        let sim_qty = qty.min(arc_avail).min(hl_avail);
                        if sim_qty > Decimal::ZERO {
                            if direction_arcus_buy {
                                self.sim_inv_arc += sim_qty;
                                self.sim_inv_xyz -= sim_qty;
                            } else {
                                self.sim_inv_arc -= sim_qty;
                                self.sim_inv_xyz += sim_qty;
                            }
                            self.arc_pnl.record_fill(
                                direction_arcus_buy,
                                sim_qty,
                                arc_px,
                                self.cfg.arcus_fee_rate(is_exit),
                            );
                            self.hl_pnl.record_fill(
                                !direction_arcus_buy,
                                sim_qty,
                                hl_px,
                                self.cfg.hl_fee_rate(is_exit),
                            );
                            self.simulated_fills = self.simulated_fills.saturating_add(1);
                            let eq = self.shadow_equity_usd(arc_mid, hl_mid)?;
                            self.engine.update_mtm_equity(eq);
                            let _ = self.daily_loss.check(eq, utc_day_now());
                        }
                        let (leg1_sig, leg2_sig, l1_fee, l2_fee) = match leg_plan.first_leg {
                            BasisVenue::Arcus => (
                                arc_px,
                                hl_px,
                                self.cfg.arcus_fee_rate(is_exit),
                                self.cfg.hl_fee_rate(is_exit),
                            ),
                            BasisVenue::Hyperliquid => (
                                hl_px,
                                arc_px,
                                self.cfg.hl_fee_rate(is_exit),
                                self.cfg.arcus_fee_rate(is_exit),
                            ),
                        };
                        self.last_is_record = Some(ImplementationShortfallRecord::compute(
                            &ImplementationShortfallInput {
                                intent_id: format!("shadow-pair-{eval_now_ms}"),
                                execution_mode: self.cfg.execution_mode,
                                direction_arcus_buy,
                                leg1_venue: leg_plan.first_leg,
                                leg2_venue: leg_plan.hedge_leg,
                                leg1_is_buy: leg_plan.first_leg_is_buy,
                                target_qty: qty,
                                leg1_signal_px: leg1_sig,
                                leg2_signal_px: leg2_sig,
                                leg1_arrival_px: leg1_sig,
                                leg2_arrival_px: leg2_sig,
                                leg1_filled_qty: sim_qty,
                                leg1_fill_px: (sim_qty > Decimal::ZERO).then_some(leg1_sig),
                                leg2_filled_qty: sim_qty,
                                leg2_fill_px: (sim_qty > Decimal::ZERO).then_some(leg2_sig),
                                orphan_unwind_qty: Decimal::ZERO,
                                orphan_unwind_px: None,
                                leg1_fee_rate: l1_fee,
                                leg2_fee_rate: l2_fee,
                                orphan_unwind_fee_rate: l1_fee,
                                funding_net_usd: 0.0,
                                signal_ts_ms: eval_now_ms,
                                arrival_ts_ms: eval_now_ms,
                                recorded_ms: eval_now_ms,
                            },
                        ));
                    }
                    BasisExecutionMode::SequentialBounded => {
                        let (l1_avail, l1_px, l2_avail, l2_px, l1_fee, l2_fee) =
                            match leg_plan.first_leg {
                                BasisVenue::Arcus => (
                                    arc_avail,
                                    arc_px,
                                    hl_avail,
                                    hl_px,
                                    self.cfg.arcus_fee_rate(is_exit),
                                    self.cfg.hl_fee_rate(is_exit),
                                ),
                                BasisVenue::Hyperliquid => (
                                    hl_avail,
                                    hl_px,
                                    arc_avail,
                                    arc_px,
                                    self.cfg.hl_fee_rate(is_exit),
                                    self.cfg.arcus_fee_rate(is_exit),
                                ),
                            };
                        let q1 = qty.min(l1_avail);
                        let mut q2 = Decimal::ZERO;
                        let mut q_unwind = Decimal::ZERO;
                        let mut unwind_px = None;
                        if q1 > Decimal::ZERO {
                            if leg_plan.first_leg == BasisVenue::Arcus {
                                if direction_arcus_buy {
                                    self.sim_inv_arc += q1;
                                } else {
                                    self.sim_inv_arc -= q1;
                                }
                                self.arc_pnl.record_fill(
                                    leg_plan.first_leg_is_buy,
                                    q1,
                                    l1_px,
                                    l1_fee,
                                );
                            } else {
                                if !direction_arcus_buy {
                                    self.sim_inv_xyz += q1;
                                } else {
                                    self.sim_inv_xyz -= q1;
                                }
                                self.hl_pnl.record_fill(
                                    leg_plan.first_leg_is_buy,
                                    q1,
                                    l1_px,
                                    l1_fee,
                                );
                            }
                            match plan_sequential_leg2(
                                &self.cfg, &leg_plan, q1, l1_px, arc_snap, hl_book, 0,
                            ) {
                                SequentialLeg2Decision::SkipHedgeZeroFirstFill => {}
                                SequentialLeg2Decision::DispatchBoundedHedge {
                                    hedge_venue,
                                    hedge_is_buy,
                                    qty: leg2_target,
                                    ..
                                } => {
                                    q2 = leg2_target.min(l2_avail);
                                    if q2 > Decimal::ZERO {
                                        if hedge_venue == BasisVenue::Hyperliquid {
                                            if hedge_is_buy {
                                                self.sim_inv_xyz += q2;
                                            } else {
                                                self.sim_inv_xyz -= q2;
                                            }
                                            self.hl_pnl.record_fill(
                                                hedge_is_buy,
                                                q2,
                                                l2_px,
                                                l2_fee,
                                            );
                                        } else {
                                            if hedge_is_buy {
                                                self.sim_inv_arc += q2;
                                            } else {
                                                self.sim_inv_arc -= q2;
                                            }
                                            self.arc_pnl.record_fill(
                                                hedge_is_buy,
                                                q2,
                                                l2_px,
                                                l2_fee,
                                            );
                                        }
                                    }
                                }
                                SequentialLeg2Decision::AbortAndFlattenLeg1 {
                                    flatten_venue,
                                    flatten_is_buy,
                                    qty: flat_qty,
                                    flatten_limit_px,
                                    ..
                                } => {
                                    q_unwind = flat_qty;
                                    unwind_px = Some(flatten_limit_px);
                                    if flatten_venue == BasisVenue::Arcus {
                                        if flatten_is_buy {
                                            self.sim_inv_arc += q_unwind;
                                        } else {
                                            self.sim_inv_arc -= q_unwind;
                                        }
                                        self.arc_pnl.record_fill(
                                            flatten_is_buy,
                                            q_unwind,
                                            flatten_limit_px,
                                            l1_fee,
                                        );
                                    } else {
                                        if flatten_is_buy {
                                            self.sim_inv_xyz += q_unwind;
                                        } else {
                                            self.sim_inv_xyz -= q_unwind;
                                        }
                                        self.hl_pnl.record_fill(
                                            flatten_is_buy,
                                            q_unwind,
                                            flatten_limit_px,
                                            l1_fee,
                                        );
                                    }
                                }
                            }
                            self.simulated_fills = self.simulated_fills.saturating_add(1);
                            let eq = self.shadow_equity_usd(arc_mid, hl_mid)?;
                            self.engine.update_mtm_equity(eq);
                            let _ = self.daily_loss.check(eq, utc_day_now());
                        }
                        self.last_is_record = Some(ImplementationShortfallRecord::compute(
                            &ImplementationShortfallInput {
                                intent_id: format!("shadow-seq-{eval_now_ms}"),
                                execution_mode: self.cfg.execution_mode,
                                direction_arcus_buy,
                                leg1_venue: leg_plan.first_leg,
                                leg2_venue: leg_plan.hedge_leg,
                                leg1_is_buy: leg_plan.first_leg_is_buy,
                                target_qty: qty,
                                leg1_signal_px: l1_px,
                                leg2_signal_px: l2_px,
                                leg1_arrival_px: l1_px,
                                leg2_arrival_px: l2_px,
                                leg1_filled_qty: q1,
                                leg1_fill_px: (q1 > Decimal::ZERO).then_some(l1_px),
                                leg2_filled_qty: q2,
                                leg2_fill_px: (q2 > Decimal::ZERO).then_some(l2_px),
                                orphan_unwind_qty: q_unwind,
                                orphan_unwind_px: unwind_px,
                                leg1_fee_rate: l1_fee,
                                leg2_fee_rate: l2_fee,
                                orphan_unwind_fee_rate: l1_fee,
                                funding_net_usd: 0.0,
                                signal_ts_ms: eval_now_ms,
                                arrival_ts_ms: eval_now_ms,
                                recorded_ms: eval_now_ms,
                            },
                        ));
                    }
                }
                self.engine.reconcile_positions(
                    self.sim_inv_arc,
                    self.sim_inv_xyz,
                    arc_rx_ms,
                    hl_rx_ms,
                    eval_now_ms,
                );
            }
            BasisAction::HedgeResidualXyz {
                is_buy,
                qty,
                limit_price,
                ..
            } => {
                let sim_qty = qty.min(if is_buy {
                    hl_book.bbo.ask_size
                } else {
                    hl_book.bbo.bid_size
                });
                if sim_qty > Decimal::ZERO {
                    if is_buy {
                        self.sim_inv_xyz += sim_qty;
                    } else {
                        self.sim_inv_xyz -= sim_qty;
                    }
                    self.hl_pnl.record_fill(
                        is_buy,
                        sim_qty,
                        limit_price,
                        self.cfg.hl_fee_rate(true),
                    );
                    self.simulated_fills = self.simulated_fills.saturating_add(1);
                }
                self.engine.reconcile_positions(
                    self.sim_inv_arc,
                    self.sim_inv_xyz,
                    arc_rx_ms,
                    hl_rx_ms,
                    eval_now_ms,
                );
            }
            BasisAction::EmergencyReduceArcus {
                is_buy,
                qty,
                limit_price,
                ..
            } => {
                let sim_qty = qty.min(if is_buy {
                    arc_snap.ask_sz
                } else {
                    arc_snap.bid_sz
                });
                if sim_qty > Decimal::ZERO {
                    if is_buy {
                        self.sim_inv_arc += sim_qty;
                    } else {
                        self.sim_inv_arc -= sim_qty;
                    }
                    self.arc_pnl.record_fill(
                        is_buy,
                        sim_qty,
                        limit_price,
                        self.cfg.arcus_fee_rate(true),
                    );
                    self.simulated_fills = self.simulated_fills.saturating_add(1);
                }
                self.engine.reconcile_positions(
                    self.sim_inv_arc,
                    self.sim_inv_xyz,
                    arc_rx_ms,
                    hl_rx_ms,
                    eval_now_ms,
                );
            }
            BasisAction::HaltAndFlatten { .. } => {
                if self.sim_inv_arc != Decimal::ZERO {
                    let is_buy = self.sim_inv_arc < Decimal::ZERO;
                    let q = self.sim_inv_arc.abs();
                    self.arc_pnl
                        .record_fill(is_buy, q, arc_mid, self.cfg.arcus_fee_rate(true));
                    self.sim_inv_arc = Decimal::ZERO;
                }
                if self.sim_inv_xyz != Decimal::ZERO {
                    let is_buy = self.sim_inv_xyz < Decimal::ZERO;
                    let q = self.sim_inv_xyz.abs();
                    self.hl_pnl
                        .record_fill(is_buy, q, hl_mid, self.cfg.hl_fee_rate(true));
                    self.sim_inv_xyz = Decimal::ZERO;
                }
                let eq = self.shadow_equity_usd(arc_mid, hl_mid)?;
                self.engine.update_mtm_equity(eq);
                let _ = self.daily_loss.check(eq, utc_day_now());
                self.engine.reconcile_positions(
                    Decimal::ZERO,
                    Decimal::ZERO,
                    arc_rx_ms,
                    hl_rx_ms,
                    eval_now_ms,
                );
            }
        }
        Ok(action)
    }

    /// Periodically reconcile shadow simulated positions against read-only live positions.
    fn reconcile_live_positions_readonly(
        &mut self,
        now_ms: u64,
        live_arc_pos: Decimal,
        live_hl_pos: Decimal,
    ) -> Option<ShadowLiveDrift> {
        if now_ms.saturating_sub(self.last_reconcile_ms) < self.cfg.account_refresh_interval_ms {
            return None;
        }
        self.last_reconcile_ms = now_ms;
        let dust = Decimal::new(1, 6);
        if (self.sim_inv_arc - live_arc_pos).abs() > dust
            || (self.sim_inv_xyz - live_hl_pos).abs() > dust
        {
            self.reconcile_drifts = self.reconcile_drifts.saturating_add(1);
            return Some(ShadowLiveDrift {
                sim_arc: self.sim_inv_arc,
                live_arc: live_arc_pos,
                sim_hl: self.sim_inv_xyz,
                live_hl: live_hl_pos,
            });
        }
        None
    }
}

/// Read-only venue account identifiers resolved for periodic shadow reconciliation.
/// Uses public/account addresses only — never reads or requires signing keys.
#[derive(Debug, Clone)]
struct ShadowReadOnlyAccounts {
    arc_account: ArcusAccount,
    hl_account: String,
}

#[derive(Debug, Clone)]
enum ShadowLivePollOutcome {
    NotDue,
    Unconfigured,
    ReconciledOk { live_arc: Decimal, live_hl: Decimal },
    DriftDetected(ShadowLiveDrift),
    Offline { error: String },
}

fn resolve_shadow_readonly_accounts(
    env_path: Option<&Path>,
) -> Result<Option<ShadowReadOnlyAccounts>> {
    let file_map = match env_path {
        Some(p) => read_env(p)?,
        None => HashMap::new(),
    };
    let lookup = |key: &str| -> Option<String> {
        file_map
            .get(key)
            .cloned()
            .or_else(|| env::var(key).ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let (Some(arc_addr), Some(hl_master)) = (
        lookup("ARCUS_ACCOUNT_ADDRESS"),
        lookup("HYPERLIQUID_ACCOUNT_ADDRESS"),
    ) else {
        return Ok(None);
    };
    let arc_idx: u8 = lookup("ARCUS_ACCOUNT_INDEX")
        .as_deref()
        .unwrap_or("0")
        .parse()
        .context("invalid ARCUS_ACCOUNT_INDEX")?;
    let vault = lookup("HYPERLIQUID_VAULT_ADDRESS");
    let (_, hl_account) = resolve_hl_trading_account(&hl_master, vault.as_deref());
    let arc_account = ArcusAccount::new(&arc_addr, arc_idx)?;
    Ok(Some(ShadowReadOnlyAccounts {
        arc_account,
        hl_account,
    }))
}

fn update_dynamic_equity_cap(
    engine: &mut ArcusXyzBasisEngine,
    cfg: &ArcusXyzBasisConfig,
    arc_eq_usd: f64,
    hl_eq_usd: f64,
) -> f64 {
    let cap = compute_dynamic_max_notional_usd(
        cfg.equity_weight,
        arc_eq_usd,
        cfg.equity_buffer_arcus_usd,
        hl_eq_usd,
        cfg.equity_buffer_hl_usd,
        cfg.leverage,
    );
    engine.set_dynamic_max_notional_usd(Some(cap));
    cap
}

fn enforce_rts6_startup_gates(
    cfg: &ArcusXyzBasisConfig,
    daily_loss: &mut DailyLossGuard,
    halt_gate: &mut PersistentHaltGate,
    session_eq: f64,
    today: i32,
    now_ms: i64,
) -> Result<()> {
    if let Err(reason) = halt_gate.can_resume(now_ms) {
        bail!("refusing startup while persistent halt is active: {reason}");
    }
    if let Some(ref cap_path) = cfg.hard_cap_file_path {
        let cap = match HardCapPolicy::load_readonly(cap_path) {
            Ok(cap) => cap,
            Err(err) => {
                let _ = halt_gate.record_sticky_breach(
                    now_ms,
                    format!("hard_cap_readonly_check_failed: {err:#}"),
                );
                return Err(err);
            }
        };
        if cfg.canary_max_order_usd > cap.max_order_usd
            || cfg.canary_max_total_notional_usd > cap.max_total_notional_usd
            || cfg.daily_loss_limit_pct > cap.max_daily_loss_pct
        {
            let reason = format!(
                "hard_cap_policy_exceeded: order={}/{} total={}/{} loss_pct={}/{}",
                cfg.canary_max_order_usd,
                cap.max_order_usd,
                cfg.canary_max_total_notional_usd,
                cap.max_total_notional_usd,
                cfg.daily_loss_limit_pct,
                cap.max_daily_loss_pct
            );
            halt_gate.record_sticky_breach(now_ms, reason.clone())?;
            bail!("{reason}");
        }
    }
    if let Err(err) = daily_loss.check(session_eq, today) {
        let _ = halt_gate.record_sticky_breach(now_ms, format!("daily_loss_breached: {err:#}"));
        return Err(err);
    }
    Ok(())
}

fn reconcile_shadow_positions_from_readings(
    shadow: &mut ShadowRunnerState,
    now_ms: u64,
    reading: Option<std::result::Result<(Decimal, Decimal), String>>,
) -> ShadowLivePollOutcome {
    if now_ms.saturating_sub(shadow.last_reconcile_ms) < shadow.cfg.account_refresh_interval_ms {
        return ShadowLivePollOutcome::NotDue;
    }
    match reading {
        None => {
            shadow.last_reconcile_ms = now_ms;
            ShadowLivePollOutcome::Unconfigured
        }
        Some(Err(error)) => {
            shadow.last_reconcile_ms = now_ms;
            ShadowLivePollOutcome::Offline { error }
        }
        Some(Ok((live_arc, live_hl))) => {
            if let Some(drift) = shadow.reconcile_live_positions_readonly(now_ms, live_arc, live_hl)
            {
                ShadowLivePollOutcome::DriftDetected(drift)
            } else {
                ShadowLivePollOutcome::ReconciledOk { live_arc, live_hl }
            }
        }
    }
}

async fn poll_and_reconcile_shadow_live_positions(
    shadow: &mut ShadowRunnerState,
    now_ms: u64,
    arc_info: &ArcusInfo,
    hl_info: &HyperliquidInfo,
    arc_market_id: u16,
    accounts: Option<&ShadowReadOnlyAccounts>,
) -> ShadowLivePollOutcome {
    if now_ms.saturating_sub(shadow.last_reconcile_ms) < shadow.cfg.account_refresh_interval_ms {
        return ShadowLivePollOutcome::NotDue;
    }
    let Some(acct) = accounts else {
        return reconcile_shadow_positions_from_readings(shadow, now_ms, None);
    };
    let (arc_res, hl_res) = tokio::join!(
        arc_info.positions(&acct.arc_account),
        hl_info.account_state_for_dex(&acct.hl_account, &shadow.cfg.hl_dex),
    );
    let reading = match (arc_res, hl_res) {
        (Ok(arc_positions), Ok(dex_state)) => {
            let live_arc = arc_positions
                .get(&arc_market_id)
                .map(|p| p.size)
                .unwrap_or(Decimal::ZERO);
            match parse_hl_market_position(&dex_state, &shadow.cfg.hl_coin) {
                Ok(live_hl) => Ok((live_arc, live_hl)),
                Err(e) => Err(format!("hl_position_parse_failed: {e:#}")),
            }
        }
        (Err(e), _) => Err(format!("arcus_readonly_positions_offline: {e:#}")),
        (_, Err(e)) => Err(format!("hl_readonly_positions_offline: {e:#}")),
    };
    reconcile_shadow_positions_from_readings(shadow, now_ms, Some(reading))
}

async fn run_shadow(config_path: &Path, duration_secs: u64, env_path: Option<&Path>) -> Result<()> {
    let cfg = load_config(config_path)?;
    let readonly_accounts = resolve_shadow_readonly_accounts(env_path)?;
    let (arc_net, hl_net) = parse_networks(&cfg.network)?;
    let arc_info = ArcusInfo::new(arc_net)?;
    let hl_info = HyperliquidInfo::new(hl_net)?;
    let _ = hl_info.warm_http().await;
    let arc_markets = arc_info.markets().await?;
    let arc_market = arc_markets
        .iter()
        .find(|m| {
            m.market_display_name
                .eq_ignore_ascii_case(&cfg.arcus_symbol)
        })
        .with_context(|| format!("unknown Arcus market {}", cfg.arcus_symbol))?;
    let hl_markets = hl_info
        .perpetual_markets((!cfg.hl_dex.is_empty()).then_some(cfg.hl_dex.as_str()))
        .await?;
    let hl_market = hl_markets
        .iter()
        .find(|m| m.asset.name == cfg.hl_coin)
        .with_context(|| format!("unknown HL market {}", cfg.hl_coin))?;
    validate_hl_market_preflight(hl_market, &cfg)?;

    let mut shadow = ShadowRunnerState::open(cfg.clone(), arc_market, &hl_market.asset)?;
    let mut corp_tracker =
        CorporateActionTracker::new(corporate_action_http_client()?, arc_net.base_url(), &cfg);
    let startup_ms = unix_ms()? as i64;
    match corp_tracker
        .poll_once(&cfg, &mut shadow.engine, startup_ms)
        .await
    {
        Ok(Some(guard)) => {
            println!(
                "{}",
                json!({
                    "mode": "shadow",
                    "event": "corporate_action_guard_active",
                    "symbol": guard.symbol,
                    "action_kind": guard.action_kind,
                    "announced_at_ms": guard.announced_at_ms,
                    "force_flat_at_ms": guard.force_flat_at_ms,
                })
            );
        }
        Ok(None) => {}
        Err(err) => {
            eprintln!(
                "{}",
                json!({
                    "mode": "shadow_warn",
                    "event": "corporate_actions_poll_error",
                    "error": err.to_string(),
                })
            );
            if cfg.corporate_actions.fail_closed_on_fetch_error {
                return Err(err);
            }
        }
    }
    let mut shm_feed = ShmBookFeed::try_open(&cfg);
    // Cancel lease is never hardcoded `true`: require verified lease whenever configured.
    let shadow_lease_verified = !cfg.require_arcus_cancel_lease;
    let started = Instant::now();
    let deadline = (duration_secs > 0).then(|| started + Duration::from_secs(duration_secs));
    let mut polls = 0_u64;
    let mut last_reconcile_status = if readonly_accounts.is_some() {
        "pending"
    } else {
        "unconfigured"
    }
    .to_string();
    let shutdown = registered_shutdown()?;
    tokio::pin!(shutdown);

    loop {
        let now_ms = unix_ms()?;
        let shm_books = shm_feed
            .as_mut()
            .and_then(|feed| feed.read_books(&cfg, now_ms));
        let (arc_snap_res, arc_rx_ms, hl_book_res, hl_rx_ms) =
            if let Some((arc_snap, hl_book, rx_ms)) = shm_books {
                (Ok(arc_snap), rx_ms, Ok(hl_book), rx_ms)
            } else {
                let ((arc_res, arc_rx_res), (hl_res, hl_rx_res)) = tokio::join!(
                    async {
                        let r = arc_info.bbo(&cfg.arcus_symbol).await;
                        (r, unix_ms())
                    },
                    async {
                        let r = hl_info.l2_book(&cfg.hl_coin).await;
                        (r, unix_ms())
                    },
                );
                let arc_rx_ms = arc_rx_res?;
                let hl_rx_ms = hl_rx_res?;
                (
                    arc_res.and_then(|b| to_arcus_snapshot(&b, arc_rx_ms)),
                    arc_rx_ms,
                    hl_res,
                    hl_rx_ms,
                )
            };
        let eval_now_ms = unix_ms()?;
        if let Err(err) = corp_tracker
            .refresh_if_due(&cfg, &mut shadow.engine, eval_now_ms as i64)
            .await
        {
            eprintln!(
                "{}",
                json!({
                    "mode": "shadow_warn",
                    "event": "corporate_actions_poll_error",
                    "ms": eval_now_ms,
                    "error": err.to_string(),
                })
            );
            if cfg.corporate_actions.fail_closed_on_fetch_error {
                return Err(err);
            }
        }
        polls += 1;
        match (arc_snap_res, hl_book_res) {
            (Ok(arc_snap), Ok(hl_book)) => {
                match poll_and_reconcile_shadow_live_positions(
                    &mut shadow,
                    eval_now_ms,
                    &arc_info,
                    &hl_info,
                    arc_market.market_id,
                    readonly_accounts.as_ref(),
                )
                .await
                {
                    ShadowLivePollOutcome::NotDue => {}
                    ShadowLivePollOutcome::Unconfigured => {
                        last_reconcile_status = "unconfigured".to_string();
                        if polls == 1 {
                            println!(
                                "{{\"mode\":\"shadow\",\"event\":\"reconcile_unconfigured\",\"reason\":\"missing_readonly_account_env\"}}"
                            );
                        }
                    }
                    ShadowLivePollOutcome::ReconciledOk { live_arc, live_hl } => {
                        last_reconcile_status = "ok".to_string();
                        println!(
                            "{{\"mode\":\"shadow\",\"event\":\"reconcile_ok\",\"sim_arc\":{},\"live_arc\":{},\"sim_hl\":{},\"live_hl\":{}}}",
                            shadow.sim_inv_arc, live_arc, shadow.sim_inv_xyz, live_hl
                        );
                    }
                    ShadowLivePollOutcome::DriftDetected(drift) => {
                        last_reconcile_status = "drift".to_string();
                        println!(
                            "{{\"mode\":\"shadow\",\"event\":\"reconcile_drift\",\"sim_arc\":{},\"live_arc\":{},\"sim_hl\":{},\"live_hl\":{}}}",
                            drift.sim_arc, drift.live_arc, drift.sim_hl, drift.live_hl
                        );
                    }
                    ShadowLivePollOutcome::Offline { error } => {
                        last_reconcile_status = "offline".to_string();
                        eprintln!(
                            "{{\"mode\":\"shadow\",\"event\":\"reconcile_offline\",\"error\":{:?}}}",
                            error
                        );
                    }
                }
                let action = shadow.step(
                    eval_now_ms,
                    arc_rx_ms,
                    hl_rx_ms,
                    &arc_snap,
                    &hl_book,
                    shadow_lease_verified,
                )?;
                let arc_mid = (arc_snap.bid_px + arc_snap.ask_px) / Decimal::TWO;
                let hl_mid = (hl_book.bbo.bid + hl_book.bbo.ask) / Decimal::TWO;
                let eq = shadow.shadow_equity_usd(arc_mid, hl_mid).unwrap_or(0.0);
                match action {
                    BasisAction::Hold { reason } => {
                        if polls == 1 || reason != "below_entry_threshold" {
                            println!(
                                "{{\"mode\":\"shadow\",\"poll\":{polls},\"ms\":{now_ms},\"eq\":{eq:.4},\"sim_fills\":{},\"reconcile_status\":\"{last_reconcile_status}\",\"action\":\"hold\",\"reason\":\"{reason}\"}}",
                                shadow.simulated_fills
                            );
                        }
                    }
                    other => {
                        println!(
                            "{{\"mode\":\"shadow\",\"poll\":{polls},\"ms\":{now_ms},\"eq\":{eq:.4},\"sim_fills\":{},\"reconcile_status\":\"{last_reconcile_status}\",\"signal\":{:?}}}",
                            shadow.simulated_fills,
                            format!("{other:?}")
                        );
                    }
                }
            }
            (arc_err, hl_err) => {
                eprintln!(
                    "shadow poll error: arcus_ok={} hl_ok={}",
                    arc_err.is_ok(),
                    hl_err.is_ok()
                );
            }
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            break;
        }
        tokio::select! {
            biased;
            _ = &mut shutdown => break,
            _ = tokio::time::sleep(Duration::from_millis(cfg.poll_interval_ms)) => {}
        }
    }
    println!(
        "{}",
        serde_json::to_string(&json!({
            "mode": "shadow_summary",
            "polls": polls,
            "simulated_fills": shadow.simulated_fills,
            "reconcile_drifts": shadow.reconcile_drifts,
            "reconcile_status": last_reconcile_status,
            "entries_signaled": shadow.engine.counters.entries_emitted,
            "leung_li_blocked": shadow.engine.counters.leung_li_blocked,
            "persist_resets": shadow.engine.counters.persist_reset_count,
        }))?
    );
    Ok(())
}

// Use the non-mutating dotenv parser so failed profiles or unit tests never mutate process env.
#[allow(deprecated)]
fn read_env(path: &Path) -> Result<HashMap<String, String>> {
    let mut values = HashMap::new();
    if path != Path::new("-") {
        let entries =
            dotenv::from_path_iter(path).with_context(|| format!("open env {}", path.display()))?;
        for entry in entries {
            let (key, value) = entry
                .map_err(|_| anyhow::anyhow!("invalid dotenv syntax in {}", path.display()))?;
            if CRED_KEYS.contains(&key.as_str()) {
                ensure!(
                    values.insert(key, value).is_none(),
                    "duplicate trading credential in {}",
                    path.display()
                );
            }
        }
    }
    for &key in CRED_KEYS {
        if !values.contains_key(key)
            && let Ok(val) = env::var(key)
        {
            values.insert(key.to_owned(), val);
        }
    }
    Ok(values)
}

struct LiveHandles {
    scopes: [String; 2],
    _account_locks: Vec<fs::File>,
    arc_account: ArcusAccount,
    arc_account_index: u8,
    arc_info: ArcusInfo,
    arc_trading: ArcusTrading,
    arc_market: ArcusMarket,
    hl_account: String,
    hl_using_vault: bool,
    hl_info: HyperliquidInfo,
    hl_trading: HyperliquidTrading,
    hl_market: PerpMarket,
    inv_arc: Decimal,
    inv_xyz: Decimal,
    hl_equity: Decimal,
    /// Arcus `/v1/account` equity, kept separate from HL equity for the dynamic notional cap.
    arc_equity: Decimal,
}

async fn load_and_preflight(
    cfg: &ArcusXyzBasisConfig,
    env_path: &Path,
    live: bool,
) -> Result<LiveHandles> {
    BasisJournal::check_clean_restart(&cfg.journal_path)?;
    let env_map = read_env(env_path)?;

    let arc_addr = env_map
        .get("ARCUS_ACCOUNT_ADDRESS")
        .context("missing ARCUS_ACCOUNT_ADDRESS")?;
    let arc_idx: u8 = env_map
        .get("ARCUS_ACCOUNT_INDEX")
        .map(String::as_str)
        .unwrap_or("0")
        .parse()
        .context("invalid ARCUS_ACCOUNT_INDEX")?;
    let arc_key_hex = env_map
        .get("ARCUS_API_PRIVATE_KEY")
        .context("missing ARCUS_API_PRIVATE_KEY")?;
    let mut arc_key_bytes = [0_u8; 32];
    hex::decode_to_slice(
        arc_key_hex.strip_prefix("0x").unwrap_or(arc_key_hex),
        &mut arc_key_bytes,
    )
    .map_err(|_| anyhow::anyhow!("ARCUS_API_PRIVATE_KEY must be a 32-byte hex signing key"))?;

    let hl_master = env_map
        .get("HYPERLIQUID_ACCOUNT_ADDRESS")
        .context("missing HYPERLIQUID_ACCOUNT_ADDRESS")?
        .clone();
    let (hl_vault, hl_account) = resolve_hl_trading_account(
        &hl_master,
        env_map.get("HYPERLIQUID_VAULT_ADDRESS").map(String::as_str),
    );
    let hl_using_vault = hl_vault.is_some();
    let hl_key_hex = env_map
        .get("HYPERLIQUID_AGENT_PRIVATE_KEY")
        .context("missing HYPERLIQUID_AGENT_PRIVATE_KEY")?;
    let hl_signer = HyperliquidSigner::from_private_key(hl_key_hex)
        .map_err(|_| anyhow::anyhow!("invalid HYPERLIQUID_AGENT_PRIVATE_KEY"))?;

    let (arc_net, hl_net) = parse_networks(&cfg.network)?;
    let arc_account = ArcusAccount::new(arc_addr, arc_idx)?;
    let scopes = risk::account_scopes(&cfg.network, arc_addr, arc_idx, &hl_account);
    let locks = if live {
        risk::account_locks(&scopes)?
    } else {
        Vec::new()
    };
    let arc_info = ArcusInfo::new(arc_net)?;
    let arc_trading = ArcusTrading::new(
        arc_net,
        ArcusSigner::new(SigningKey::from_bytes(&arc_key_bytes), arc_addr, arc_idx)?,
    )?;
    let _ = arc_trading.warm_http().await;
    let hl_info = HyperliquidInfo::new(hl_net)?;
    hl_info.validate_agent(&hl_signer, &hl_master).await?;
    let _ = hl_info.warm_http().await;
    let hl_trading = HyperliquidTrading::with_shared_nonce(
        hl_info.clone(),
        hl_signer,
        hl_vault,
        SharedNoncePool::default(),
    )?;

    let arc_markets = arc_info.markets().await?;
    let arc_market = arc_markets
        .into_iter()
        .find(|m| {
            m.market_display_name
                .eq_ignore_ascii_case(&cfg.arcus_symbol)
        })
        .with_context(|| format!("unknown Arcus market {}", cfg.arcus_symbol))?;
    let hl_markets = hl_info
        .perpetual_markets((!cfg.hl_dex.is_empty()).then_some(cfg.hl_dex.as_str()))
        .await?;
    let hl_market = hl_markets
        .into_iter()
        .find(|m| m.asset.name == cfg.hl_coin)
        .with_context(|| format!("unknown HL market {}", cfg.hl_coin))?;
    validate_hl_market_preflight(&hl_market, cfg)?;

    let window = HistoryWindow::default();
    let (arc_open, hl_open, arc_positions, arc_summary, core_state, dex_state) = tokio::try_join!(
        arc_info.open_orders(&arc_account, &window),
        hl_info.open_orders_for_dex(&hl_account, &cfg.hl_dex),
        arc_info.positions(&arc_account),
        arc_info.account(&arc_account),
        hl_info.account_state(&hl_account),
        hl_info.account_state_for_dex(&hl_account, &cfg.hl_dex),
    )?;
    ensure!(
        arc_open.is_empty() && hl_open.is_empty(),
        "refusing startup with open orders on Arcus ({}) or HL ({})",
        arc_open.len(),
        hl_open.len()
    );
    let inv_arc = arc_positions
        .get(&arc_market.market_id)
        .map(|p| p.size)
        .unwrap_or(Decimal::ZERO);
    let inv_xyz = parse_hl_market_position(&dex_state, &cfg.hl_coin)?;
    let hl_equity = aggregate_multi_dex_equity(&core_state, &[(&cfg.hl_dex, &dex_state)])?;

    validate_flat_start(inv_arc, inv_xyz)?;
    ensure_account_time(cfg, unix_ms()?, core_state.time, dex_state.time)?;
    Ok(LiveHandles {
        scopes,
        _account_locks: locks,
        arc_account,
        arc_account_index: arc_idx,
        arc_info,
        arc_trading,
        arc_market,
        hl_account,
        hl_using_vault,
        hl_info,
        hl_trading,
        hl_market,
        inv_arc,
        inv_xyz,
        hl_equity,
        arc_equity: arc_summary.equity,
    })
}

fn validate_flat_start(arc: Decimal, hl: Decimal) -> Result<()> {
    ensure!(
        arc.is_zero() && hl.is_zero(),
        "normal startup requires both configured markets flat; reconcile existing exposure"
    );
    Ok(())
}

fn ensure_account_time(cfg: &ArcusXyzBasisConfig, now: u64, core: u64, dex: u64) -> Result<()> {
    for ts in [core, dex] {
        ensure!(
            ts > 0
                && ts <= now.saturating_add(cfg.max_venue_clock_skew_ms)
                && now.saturating_sub(ts)
                    <= cfg
                        .max_hl_book_age_ms
                        .saturating_add(cfg.max_venue_clock_skew_ms),
            "stale or invalid HL account valuation"
        );
    }
    Ok(())
}

/// While an unplanned net-delta emergency is active (e.g. the profitable leg was ADL-trimmed),
/// block any action that would INCREASE gross exposure: new pair entries, and — critically — a
/// NON-reduce-only residual hedge on the just-deleveraged leg. That re-hedge would grow gross
/// toward/over the `<= 1.0x` leverage cap and invite immediate re-ADL. A `reduce_only`
/// residual hedge is risk-reducing and stays permitted, as do exits.
fn adl_delta_blocks_action(action: &BasisAction, adl: &AdlDeltaAction) -> bool {
    if !matches!(adl, AdlDeltaAction::EmergencyReduceLeg { .. }) {
        return false;
    }
    match action {
        BasisAction::EnterPairIoc { .. } => true,
        BasisAction::HedgeResidualXyz { reduce_only, .. }
        | BasisAction::EmergencyReduceArcus { reduce_only, .. } => !reduce_only,
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq)]
enum OracleGateOutcome {
    Allow,
    BlockEntryMissingOracle,
    BlockEntryStaleOracle { age_ms: u64 },
    BlockEntryDiverged { divergence_bps: f64 },
    InvalidOracle { error: String },
}

/// Inputs describing the freshness of the HL oracle price used by the divergence gate.
/// `source_ms` is the oracle's exchange source clock; `now_ms` is local receipt time. Keeping
/// them distinct lets the gate reject a stale cached oracle that still looks aligned to a
/// freshly-moved book (a source clock is never treated as a receipt clock).
#[derive(Debug, Clone, Copy, PartialEq)]
struct OracleFreshness {
    source_ms: u64,
    now_ms: u64,
    max_age_ms: u64,
    max_future_skew_ms: u64,
}

impl OracleFreshness {
    /// Age of the oracle in ms, saturating. A source clock ahead of local time ages to 0.
    fn age_ms(&self) -> u64 {
        self.now_ms.saturating_sub(self.source_ms)
    }
    fn is_future_skewed(&self) -> bool {
        self.source_ms > self.now_ms.saturating_add(self.max_future_skew_ms)
    }
    fn is_stale(&self) -> bool {
        self.source_ms == 0
            || self.now_ms == 0
            || self.is_future_skewed()
            || self.age_ms() > self.max_age_ms
    }
}

fn evaluate_action_oracle_gate(
    action: &BasisAction,
    reference_mid: Decimal,
    hl_oracle_px: Option<Decimal>,
    max_oracle_divergence_bps: f64,
    freshness: OracleFreshness,
) -> OracleGateOutcome {
    if matches!(action, BasisAction::Hold { .. }) {
        return OracleGateOutcome::Allow;
    }
    let is_new_entry = matches!(action, BasisAction::EnterPairIoc { .. });
    match hl_oracle_px {
        None => {
            if is_new_entry {
                OracleGateOutcome::BlockEntryMissingOracle
            } else {
                OracleGateOutcome::Allow
            }
        }
        Some(oracle_px) => {
            // Fail closed on a stale oracle for NEW entries only: a cached oracle that lags the
            // book can both falsely pass the divergence check and justify an entry. Reduce/close
            // paths stay open so risk can always be unwound.
            if is_new_entry && freshness.is_stale() {
                return OracleGateOutcome::BlockEntryStaleOracle {
                    age_ms: freshness.age_ms(),
                };
            }
            match evaluate_oracle_divergence_bps(
                reference_mid,
                oracle_px,
                max_oracle_divergence_bps,
            ) {
                Err(err) => OracleGateOutcome::InvalidOracle {
                    error: err.to_string(),
                },
                Ok((div_bps, TailRiskAction::ReduceOnly)) if is_new_entry => {
                    OracleGateOutcome::BlockEntryDiverged {
                        divergence_bps: div_bps,
                    }
                }
                Ok(_) => OracleGateOutcome::Allow,
            }
        }
    }
}

/// Thin venue adapter over the venue-agnostic [`GenericShmBookFeed`].
/// Converts [`NormalizedBookSnapshot`] slots into `ArcusBookSnapshot` and `hyperliquid::ValidatedBook`,
/// preserving strict `cfg.book_problem` clock/spread checks and automatic REST fallback.
struct ShmBookFeed {
    inner: GenericShmBookFeed,
    hl_coin: String,
}

fn convert_normalized_shm_pair(
    cfg: &ArcusXyzBasisConfig,
    hl_coin: &str,
    now_ms: u64,
    arc_norm: aleph_tx::shm_book::NormalizedBookSnapshot,
    hl_norm: aleph_tx::shm_book::NormalizedBookSnapshot,
) -> Option<(ArcusBookSnapshot, hyperliquid::ValidatedBook, u64)> {
    // Never alias or clamp venue `source_ms` into local receipt time: without an
    // independent feeder receipt clock, fail closed so callers fall back to REST (`unix_ms()`).
    let arc_rx_ms = arc_norm.feeder_receipt_ms?;
    let hl_rx_ms = hl_norm.feeder_receipt_ms?;
    let arc_snap = ArcusBookSnapshot {
        source_ms: arc_norm.source_ms,
        receipt_ms: arc_rx_ms,
        bid_px: arc_norm.bid_px,
        bid_sz: arc_norm.bid_sz,
        ask_px: arc_norm.ask_px,
        ask_sz: arc_norm.ask_sz,
    };
    let hl_bbo = hyperliquid::BestBidAsk {
        coin: hl_coin.to_owned(),
        timestamp_ms: hl_norm.source_ms,
        bid: hl_norm.bid_px,
        bid_size: hl_norm.bid_sz,
        ask: hl_norm.ask_px,
        ask_size: hl_norm.ask_sz,
    };
    let hl_book = hyperliquid::ValidatedBook {
        bbo: hl_bbo,
        bids: hl_norm.bids.to_vec(),
        asks: hl_norm.asks.to_vec(),
    };
    if cfg
        .book_problem(now_ms, &arc_snap, &hl_book, hl_rx_ms)
        .is_some()
    {
        return None;
    }
    Some((arc_snap, hl_book, hl_rx_ms))
}

impl ShmBookFeed {
    fn try_open(cfg: &ArcusXyzBasisConfig) -> Option<Self> {
        let pair_cfg = ShmPairFeedConfig {
            enabled: cfg.shm_book_feed.enabled,
            bbo_shm_path: cfg.shm_book_feed.bbo_shm_path.clone(),
            depth_shm_path: cfg.shm_book_feed.depth_shm_path.clone(),
            symbol_id: cfg.shm_book_feed.symbol_id,
            primary_exchange_id: cfg.shm_book_feed.arcus_exchange_id,
            hedge_exchange_id: cfg.shm_book_feed.hl_exchange_id,
        };
        match GenericShmBookFeed::open(&pair_cfg) {
            Ok(Some(inner)) => Some(Self {
                inner,
                hl_coin: cfg.hl_coin.clone(),
            }),
            Ok(None) => None,
            Err(err) => {
                eprintln!(
                    "shm_book_feed unavailable at {} ({err}); falling back to REST",
                    cfg.shm_book_feed.bbo_shm_path
                );
                None
            }
        }
    }

    fn read_books(
        &mut self,
        cfg: &ArcusXyzBasisConfig,
        now_ms: u64,
    ) -> Option<(ArcusBookSnapshot, hyperliquid::ValidatedBook, u64)> {
        let (arc_norm, hl_norm) = self.inner.read_pair()?;
        convert_normalized_shm_pair(cfg, &self.hl_coin, now_ms, arc_norm, hl_norm)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RuntimeHlMarketStatus {
    Normal,
    ReduceOnly { reason: String },
    HaltAndFlatten { reason: String },
}

fn evaluate_runtime_hl_market_policy(
    hl_market: Option<&PerpMarket>,
    cfg: &ArcusXyzBasisConfig,
) -> RuntimeHlMarketStatus {
    let Some(market) = hl_market else {
        return RuntimeHlMarketStatus::ReduceOnly {
            reason: format!("missing runtime HL market metadata for {}", cfg.hl_coin),
        };
    };
    if market.asset.is_delisted {
        return RuntimeHlMarketStatus::HaltAndFlatten {
            reason: format!("HL market {} is delisted at runtime", cfg.hl_coin),
        };
    }
    match validate_hl_market_preflight(market, cfg) {
        Ok(()) => RuntimeHlMarketStatus::Normal,
        Err(err) => RuntimeHlMarketStatus::ReduceOnly {
            reason: format!("{err:#}"),
        },
    }
}

#[derive(Clone)]
struct VenueSnapshot {
    core_time: u64,
    inv_arc: Decimal,
    inv_xyz: Decimal,
    hl_equity: Decimal,
    /// Arcus `/v1/account` equity sampled with the same reconcile as `hl_equity`.
    arc_equity: Decimal,
    hl_margin_used: Decimal,
    hl_liq_px: Option<Decimal>,
    hl_oracle_px: Option<Decimal>,
    hl_market: Option<PerpMarket>,
    hl_account_time_ms: u64,
}

impl VenueSnapshot {
    /// Per-venue account equities `(arcus, hl)` for the dynamic notional cap. Each leg uses its
    /// own venue-reported equity; a value that cannot convert is `0.0`, which closes the cap
    /// (`compute_dynamic_max_notional_usd` takes the smaller leg) rather than borrowing equity
    /// from the other venue.
    fn leg_equities_usd(&self) -> (f64, f64) {
        (
            self.arc_equity.to_f64().unwrap_or(0.0),
            self.hl_equity.to_f64().unwrap_or(0.0),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BudgetVenue {
    Arcus,
    Hl,
}

impl BudgetVenue {
    fn label(self) -> &'static str {
        match self {
            Self::Arcus => "arcus_rate_limited",
            Self::Hl => "hl_rate_limited",
        }
    }
}

#[derive(Debug)]
struct VenueTaggedError {
    venue: BudgetVenue,
    source: anyhow::Error,
}

impl std::fmt::Display for VenueTaggedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.source, f)
    }
}

impl std::error::Error for VenueTaggedError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

fn tag_venue_err(venue: BudgetVenue, err: anyhow::Error) -> anyhow::Error {
    anyhow::Error::new(VenueTaggedError { venue, source: err })
}

fn venue_from_error(err: &anyhow::Error) -> Option<BudgetVenue> {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<VenueTaggedError>().map(|t| t.venue))
}

async fn reconcile_both_venues(
    handles: &LiveHandles,
    cfg: &ArcusXyzBasisConfig,
) -> Result<VenueSnapshot> {
    let (arc_res, arc_acct_res, core_res, dex_res, markets_res) = tokio::join!(
        handles.arc_info.positions(&handles.arc_account),
        handles.arc_info.account(&handles.arc_account),
        handles.hl_info.account_state(&handles.hl_account),
        handles
            .hl_info
            .account_state_for_dex(&handles.hl_account, &cfg.hl_dex),
        handles
            .hl_info
            .perpetual_markets((!cfg.hl_dex.is_empty()).then_some(cfg.hl_dex.as_str())),
    );
    let arc_positions = arc_res.map_err(|e| tag_venue_err(BudgetVenue::Arcus, e))?;
    let arc_equity = arc_acct_res
        .map_err(|e| tag_venue_err(BudgetVenue::Arcus, e))?
        .equity;
    let core_state = core_res.map_err(|e| tag_venue_err(BudgetVenue::Hl, e))?;
    let dex_state = dex_res.map_err(|e| tag_venue_err(BudgetVenue::Hl, e))?;
    let hl_market = markets_res
        .map_err(|e| tag_venue_err(BudgetVenue::Hl, e))?
        .into_iter()
        .find(|m| m.asset.name == cfg.hl_coin);
    let hl_oracle_px = hl_market.as_ref().map(|m| m.oracle_price);
    let inv_arc = arc_positions
        .get(&handles.arc_market.market_id)
        .map(|p| p.size)
        .unwrap_or(Decimal::ZERO);
    let inv_xyz = parse_hl_market_position(&dex_state, &cfg.hl_coin)?;
    let hl_equity = aggregate_multi_dex_equity(&core_state, &[(&cfg.hl_dex, &dex_state)])?;
    let hl_margin_used =
        aggregate_multi_dex_margin_used(&core_state, &[(&cfg.hl_dex, &dex_state)])?;
    let hl_liq_px = parse_hl_market_liquidation_px(&dex_state, &cfg.hl_coin)?;
    Ok(VenueSnapshot {
        core_time: core_state.time,
        inv_arc,
        inv_xyz,
        hl_equity,
        arc_equity,
        hl_margin_used,
        hl_liq_px,
        hl_oracle_px,
        hl_market,
        hl_account_time_ms: dex_state.time,
    })
}

struct Valuation {
    sampled_at: Instant,
    sampled_ms: u64,
    arc: ArcusBookSnapshot,
    hl: hyperliquid::ValidatedBook,
    hl_rx: u64,
    account: VenueSnapshot,
}

impl Valuation {
    fn fresh(&self, cfg: &ArcusXyzBasisConfig, now: u64) -> Result<()> {
        if let Some(reason) = cfg.book_problem(now, &self.arc, &self.hl, self.hl_rx) {
            bail!("{reason}");
        }
        let stamps = [
            self.arc.source_ms,
            self.hl.bbo.timestamp_ms,
            self.account.core_time,
            self.account.hl_account_time_ms,
        ];
        let spread = stamps.iter().max().unwrap() - stamps.iter().min().unwrap();
        ensure!(
            spread
                <= cfg
                    .max_arcus_book_age_ms
                    .min(cfg.max_hl_book_age_ms)
                    .saturating_add(cfg.max_venue_clock_skew_ms),
            "legs and account valuation times are too far apart"
        );
        ensure_account_time(
            cfg,
            now,
            self.account.core_time,
            self.account.hl_account_time_ms,
        )
    }
    fn admits(
        &self,
        cfg: &ArcusXyzBasisConfig,
        now: u64,
        mono: Instant,
        lease_ok: bool,
        stopping: bool,
    ) -> bool {
        let elapsed = mono
            .saturating_duration_since(self.sampled_at)
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        !stopping
            && lease_ok
            && self
                .fresh(cfg, now.max(self.sampled_ms.saturating_add(elapsed)))
                .is_ok()
    }
    fn admit_journaled(
        &self,
        cfg: &ArcusXyzBasisConfig,
        exposure_lease: Option<&CancelLeaseSupervisor>,
        stopping: bool,
        journal: &BasisJournal,
        intent_id: &str,
        engine: &mut ArcusXyzBasisEngine,
    ) -> Result<bool> {
        let now = unix_ms()?;
        let mono = Instant::now();
        let today = utc_day_now();
        if self.admits(
            cfg,
            now,
            mono,
            exposure_lease
                .is_none_or(|sup| sup.allows_new_exposure(ARCUS_DMS_TRACK_ID, mono, today)),
            stopping,
        ) {
            return Ok(true);
        }
        journal.append(&BasisJournalEvent::IntentNotSent {
            intent_id: intent_id.into(),
            journal_ms: now,
        })?;
        engine.reconcile_positions(
            self.account.inv_arc,
            self.account.inv_xyz,
            self.arc.receipt_ms,
            self.hl_rx,
            now,
        );
        Ok(false)
    }
    fn mid(&self) -> Decimal {
        (self.arc.bid_px + self.arc.ask_px) * Decimal::new(5, 1)
    }
    fn verify_positions(&self, arc: Decimal, hl: Decimal) -> Result<()> {
        ensure!(
            self.account.inv_arc == arc && self.account.inv_xyz == hl,
            "positions differ from reconciled inventory"
        );
        Ok(())
    }
}

const KNOWN_POLL_REASONS: &[&str] = &[
    "invalid_eval_time",
    "stale_arcus_book",
    "stale_xyz_book",
    "stale_arcus_source_book",
    "stale_xyz_source_book",
    "invalid_arcus_book",
    "invalid_arcus_receipt_time",
    "invalid_xyz_receipt_time",
    "invalid_arcus_source_time",
    "invalid_xyz_source_time",
    "legs and account valuation times are too far apart",
    "stale or invalid HL account valuation",
];

fn should_refresh_account(last_refresh: Option<Instant>, now: Instant, interval_ms: u64) -> bool {
    match last_refresh {
        None => true,
        Some(prev) => now.saturating_duration_since(prev) >= Duration::from_millis(interval_ms),
    }
}

fn classify_poll_error(err: &anyhow::Error) -> &'static str {
    for cause in err.chain() {
        let msg = cause.to_string();
        for &reason in KNOWN_POLL_REASONS {
            if msg.contains(reason) {
                return reason;
            }
        }
    }
    "poll_failed"
}

async fn fetch_rest_books(
    handles: &LiveHandles,
    cfg: &ArcusXyzBasisConfig,
) -> Result<(ArcusBookSnapshot, hyperliquid::ValidatedBook, u64)> {
    let (arc_res, hl_res) = tokio::join!(
        async {
            let bbo = handles
                .arc_info
                .bbo(&cfg.arcus_symbol)
                .await
                .map_err(|e| tag_venue_err(BudgetVenue::Arcus, e))?;
            to_arcus_snapshot(&bbo, unix_ms()?)
        },
        async {
            let book = handles
                .hl_info
                .l2_book(&cfg.hl_coin)
                .await
                .map_err(|e| tag_venue_err(BudgetVenue::Hl, e))?;
            Ok::<_, anyhow::Error>((book, unix_ms()?))
        },
    );
    let arc = arc_res?;
    let (hl, hl_rx) = hl_res?;
    Ok((arc, hl, hl_rx))
}

async fn valuation(handles: &LiveHandles, cfg: &ArcusXyzBasisConfig) -> Result<Valuation> {
    valuation_with_shm(handles, cfg, None).await
}

async fn valuation_with_shm(
    handles: &LiveHandles,
    cfg: &ArcusXyzBasisConfig,
    shm_feed: Option<&mut ShmBookFeed>,
) -> Result<Valuation> {
    let (arc, hl, hl_rx, account) = if let Some(feed) = shm_feed {
        let account = reconcile_both_venues(handles, cfg).await?;
        let now_ms = unix_ms()?;
        let (arc, hl, hl_rx) = match feed.read_books(cfg, now_ms) {
            Some(books) => books,
            None => fetch_rest_books(handles, cfg).await?,
        };
        (arc, hl, hl_rx, account)
    } else {
        let (books_res, account_res) = tokio::join!(
            fetch_rest_books(handles, cfg),
            reconcile_both_venues(handles, cfg),
        );
        let (arc, hl, hl_rx) = books_res?;
        let account = account_res?;
        (arc, hl, hl_rx, account)
    };
    let v = Valuation {
        sampled_at: Instant::now(),
        sampled_ms: unix_ms()?,
        arc,
        hl,
        hl_rx,
        account,
    };
    v.fresh(cfg, unix_ms()?)?;
    Ok(v)
}

async fn poll_valuation(
    handles: &LiveHandles,
    cfg: &ArcusXyzBasisConfig,
    cached_account: &mut Option<(VenueSnapshot, Instant)>,
    mut shm_feed: Option<&mut ShmBookFeed>,
) -> Result<(Valuation, bool)> {
    let now = Instant::now();
    let last_refresh = cached_account.as_ref().map(|(_, t)| *t);
    if !should_refresh_account(last_refresh, now, cfg.account_refresh_interval_ms)
        && let Some((cached, _)) = cached_account.as_ref()
    {
        let cached_snap = cached.clone();
        let now_ms = unix_ms()?;
        let (arc, hl, hl_rx) = if let Some(books) = shm_feed
            .as_deref_mut()
            .and_then(|feed| feed.read_books(cfg, now_ms))
        {
            books
        } else {
            fetch_rest_books(handles, cfg).await?
        };
        let sampled_ms = unix_ms()?;
        let v = Valuation {
            sampled_at: Instant::now(),
            sampled_ms,
            arc,
            hl,
            hl_rx,
            account: cached_snap,
        };
        match v.fresh(cfg, unix_ms()?) {
            Ok(()) => return Ok((v, false)),
            Err(err)
                if matches!(
                    classify_poll_error(&err),
                    "legs and account valuation times are too far apart"
                        | "stale or invalid HL account valuation"
                ) => {}
            Err(err) => return Err(err),
        }
    }
    *cached_account = None;
    let v = valuation_with_shm(handles, cfg, shm_feed).await?;
    *cached_account = Some((v.account.clone(), v.sampled_at));
    Ok((v, true))
}

async fn reconcile_both_venues_with_retry(
    handles: &LiveHandles,
    cfg: &ArcusXyzBasisConfig,
) -> Result<VenueSnapshot> {
    retry_with_backoff(RECONCILE_MAX_ATTEMPTS, RECONCILE_BASE_BACKOFF_MS, || {
        reconcile_both_venues(handles, cfg)
    })
    .await
}

async fn query_arcus_order_opt(
    handles: &LiveHandles,
    order_id: Option<&str>,
) -> Result<Option<arcus::Order>> {
    match order_id {
        Some(oid) => handles.arc_info.order(&handles.arc_account, oid).await,
        None => Ok(None),
    }
}

async fn verify_intent_round(
    handles: &LiveHandles,
    cfg: &ArcusXyzBasisConfig,
    arc_ctx: Option<(&ArcusLegIntent, &ArcusSubmitOutcome)>,
    hl_ctx: Option<(&HlLegIntent, &HlSubmitOutcome)>,
) -> std::result::Result<
    Option<(
        Option<VerifiedLegTerminal>,
        Option<VerifiedLegTerminal>,
        VenueSnapshot,
    )>,
    anyhow::Error,
> {
    let hl_evidence = match hl_ctx {
        Some((hl_intent, _)) => Some(tokio::try_join!(
            handles
                .hl_info
                .order_by_client_id(&handles.hl_account, &hl_intent.cloid),
            handles
                .hl_info
                .open_orders_for_dex(&handles.hl_account, &cfg.hl_dex),
        )?),
        None => None,
    };

    let arc_evidence = match arc_ctx {
        Some((arc_intent, arc_submit)) => {
            let oid = match arc_submit {
                ArcusSubmitOutcome::GatewayAccepted { order_id, .. }
                | ArcusSubmitOutcome::GatewayRejected { order_id, .. } => order_id.as_deref(),
                ArcusSubmitOutcome::HardRejected { .. } | ArcusSubmitOutcome::Ambiguous { .. } => {
                    None
                }
            };
            let arc_win = HistoryWindow {
                from_us: Some(arc_intent.sent_at_us.saturating_sub(5_000_000)),
                to_us: None,
                limit: Some(100),
            };
            let (direct_ord, arc_open, arc_hist, arc_fills) = tokio::try_join!(
                query_arcus_order_opt(handles, oid),
                handles.arc_info.open_orders(&handles.arc_account, &arc_win),
                handles
                    .arc_info
                    .order_history(&handles.arc_account, &arc_win),
                handles.arc_info.fills(&handles.arc_account, &arc_win),
            )?;
            Some((direct_ord, arc_open, arc_hist, arc_fills))
        }
        None => None,
    };

    let snap = reconcile_both_venues(handles, cfg).await?;
    let hl_proof = match (hl_ctx, hl_evidence.as_ref()) {
        (Some((hl_intent, hl_submit)), Some((hl_lookup, hl_open))) => verify_hl_leg_terminal(
            hl_intent,
            hl_submit,
            hl_lookup,
            hl_open,
            snap.inv_xyz,
            snap.hl_account_time_ms,
        )?
        .map(Some),
        (None, None) => Some(None),
        _ => unreachable!(),
    };
    let arc_proof = match (arc_ctx, arc_evidence.as_ref()) {
        (Some((arc_intent, arc_submit)), Some((direct_ord, arc_open, arc_hist, arc_fills))) => {
            verify_arcus_leg_terminal(
                arc_intent,
                arc_submit,
                direct_ord.as_ref(),
                arc_open,
                arc_hist,
                arc_fills,
                snap.inv_arc,
            )?
            .map(Some)
        }
        (None, None) => Some(None),
        _ => unreachable!(),
    };
    match (arc_proof, hl_proof) {
        (Some(arc_p), Some(hl_p)) => Ok(Some((arc_p, hl_p, snap))),
        _ => Ok(None),
    }
}

struct FinalizedIntentResult {
    hl_rejected: bool,
    arc_proof: Option<VerifiedLegTerminal>,
    hl_proof: Option<VerifiedLegTerminal>,
}

#[allow(clippy::too_many_arguments)]
async fn finalize_reconciled_intent(
    handles: &LiveHandles,
    cfg: &ArcusXyzBasisConfig,
    journal: &BasisJournal,
    telemetry: Option<&TelemetrySink>,
    engine: &mut ArcusXyzBasisEngine,
    basis: &mut EquityBasis,
    session_start_equity: f64,
    daily_loss: &mut DailyLossGuard,
    session_eq: &mut f64,
    lease_ok: bool,
    kind: &str,
    intent_id: String,
    arc_ctx: Option<(&ArcusLegIntent, &ArcusSubmitOutcome)>,
    hl_ctx: Option<(&HlLegIntent, &HlSubmitOutcome)>,
    exec_ms: f64,
    halt_gate: Option<&mut PersistentHaltGate>,
) -> Result<FinalizedIntentResult> {
    let rec_started = Instant::now();
    let mut resolved: Option<(
        Option<VerifiedLegTerminal>,
        Option<VerifiedLegTerminal>,
        VenueSnapshot,
    )> = None;
    for attempt in 0..RECONCILE_MAX_ATTEMPTS {
        match verify_intent_round(handles, cfg, arc_ctx, hl_ctx).await {
            Ok(Some(res)) => {
                resolved = Some(res);
                break;
            }
            Ok(None) if attempt + 1 < RECONCILE_MAX_ATTEMPTS => {}
            Ok(None) => {
                if let Some(sink) = telemetry {
                    let _ = sink.stopped().await;
                }
                bail!(
                    "authoritative reconciliation remained non-terminal for {intent_id}; keeping restart barrier armed"
                );
            }
            Err(err) => {
                // Fatal invariants (e.g. Resting IOC, duplicate/mismatched order identity, malformed position)
                // abort immediately without clearing IntentOpen or releasing the flight lock.
                let err_msg = err.to_string();
                let is_fatal_verify = hl_ctx
                    .is_some_and(|(_, hl_submit)| is_fatal_verify_error(hl_submit, &err_msg))
                    || arc_ctx.is_some()
                        && is_fatal_verify_error(&HlSubmitOutcome::CanceledAck, &err_msg);
                if is_fatal_verify || attempt + 1 >= RECONCILE_MAX_ATTEMPTS {
                    if let Some(sink) = telemetry {
                        let _ = sink.stopped().await;
                    }
                    return Err(err);
                }
            }
        }
        let shift = u32::try_from(attempt.min(5)).unwrap_or(5);
        let delay_ms = RECONCILE_BASE_BACKOFF_MS.saturating_mul(1_u64 << shift);
        if delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
    }
    let (arc_proof, hl_proof, snap) = resolved
        .context("missing resolved authoritative intent proof; keeping restart barrier armed")?;

    let reconcile_ms = rec_started.elapsed().as_secs_f64() * 1_000.0;
    let terminal_status = if arc_ctx.is_some() && hl_ctx.is_some() {
        "reconciled_verified_pair"
    } else {
        "reconciled_verified_residual"
    };
    let is_exit = kind == "exit_pair";
    let hl_fee_rate = cfg.hl_fee_rate(is_exit);
    let arcus_fee_rate = cfg.arcus_fee_rate(is_exit);
    if let Some(hl_p) = &hl_proof
        && let Some((hl_intent, _)) = hl_ctx
    {
        let signed_hl_fill = if hl_intent.is_buy {
            hl_p.filled_qty
        } else {
            -hl_p.filled_qty
        };
        if let Some(sink) = telemetry
            && let Some(rec) = build_xyz_hedge_fill_record(
                hl_intent.cloid.clone(),
                signed_hl_fill,
                hl_p.avg_price,
                hl_intent.limit_price,
                snap.inv_xyz,
                hl_fee_rate,
            )
        {
            sink.hedge_fill(rec);
        }
    }
    if let Some(arc_p) = &arc_proof
        && let Some((arc_i, _)) = arc_ctx
        && arc_p.filled_qty > Decimal::ZERO
    {
        basis.arc.record_fill(
            matches!(arc_i.side, ArcusSide::Buy),
            arc_p.filled_qty,
            arc_p.avg_price.unwrap_or(arc_i.limit_price),
            arcus_fee_rate,
        );
    }
    ensure!(
        basis.arc.position() == snap.inv_arc,
        "fill ledger differs from authoritative Arcus position"
    );
    let v = retry_with_backoff(RECONCILE_MAX_ATTEMPTS, RECONCILE_BASE_BACKOFF_MS, || {
        valuation(handles, cfg)
    })
    .await?;
    v.verify_positions(snap.inv_arc, snap.inv_xyz)?;
    ensure!(
        v.account.hl_account_time_ms >= snap.hl_account_time_ms,
        "account watermark regressed"
    );
    let arc_snap = &v.arc;
    let (equity, hl_delta, arc_est_pnl) = basis.equity(v.account.hl_equity, v.mid())?;
    *session_eq = equity;
    basis.persist(cfg)?;
    // Preserve a sticky loss breach before disarming the intent restart barrier.
    let loss_check = daily_loss.check(equity, utc_day_now());
    engine.reconcile_positions(
        snap.inv_arc,
        snap.inv_xyz,
        arc_snap.receipt_ms,
        v.hl_rx,
        unix_ms()?,
    );
    if let Err(err) = loss_check {
        if let Some(gate) = halt_gate {
            let now_ms = unix_ms().unwrap_or(0) as i64;
            let _ = gate.record_sticky_breach(now_ms, format!("daily_loss_breached: {err:#}"));
        }
        emit_basis_snapshot(
            telemetry,
            cfg,
            *session_eq,
            session_start_equity,
            daily_loss,
            engine,
            arc_snap,
            lease_ok,
            true,
        );
        let _ = handle_canary_shutdown(
            "daily_loss_breached",
            handles,
            cfg,
            journal,
            telemetry,
            None,
        )
        .await;
        return Err(err);
    }
    journal.append(&BasisJournalEvent::IntentTerminal {
        intent_id: intent_id.clone(),
        status: terminal_status.into(),
        inv_arc: snap.inv_arc,
        inv_xyz: snap.inv_xyz,
        journal_ms: unix_ms()?,
        arcus_status: arc_proof.as_ref().map(|p| p.status.clone()),
        arcus_filled_qty: arc_proof.as_ref().map(|p| p.filled_qty),
        hl_status: hl_proof.as_ref().map(|p| p.status.clone()),
        hl_filled_qty: hl_proof.as_ref().map(|p| p.filled_qty),
        hl_terminal_at_ms: hl_proof.as_ref().and_then(|p| p.terminal_at_ms),
        hl_account_time_ms: hl_proof.as_ref().and_then(|p| p.account_time_ms),
    })?;
    emit_basis_snapshot(
        telemetry,
        cfg,
        *session_eq,
        session_start_equity,
        daily_loss,
        engine,
        arc_snap,
        lease_ok,
        false,
    );
    println!(
        "{}",
        json!({
            "mode": "cycle_exec",
            "kind": kind,
            "intent_id": intent_id,
            "arc_status": arc_proof.as_ref().map(|p| p.status.as_str()),
            "arc_filled": arc_proof.as_ref().map(|p| p.filled_qty.to_string()),
            "hl_status": hl_proof.as_ref().map(|p| p.status.as_str()),
            "hl_filled": hl_proof.as_ref().map(|p| p.filled_qty.to_string()),
            "hl_account_time_ms": hl_proof.as_ref().and_then(|p| p.account_time_ms),
            "hl_reported_equity_delta_usd": (hl_delta * 10_000.0).round() / 10_000.0,
            "arcus_estimated_pnl_usd": (arc_est_pnl * 10_000.0).round() / 10_000.0,
            "arcus_pnl_resynced": basis.arc.resynced(),
            "combined_guard_equity_usd": (*session_eq * 10_000.0).round() / 10_000.0,
            "exec_ms": (exec_ms * 10.0).round() / 10.0,
            "reconcile_ms": (reconcile_ms * 10.0).round() / 10.0,
            "inv_arc": snap.inv_arc.to_string(),
            "inv_xyz": snap.inv_xyz.to_string(),
            "status": terminal_status,
        })
    );
    let hl_rejected = hl_ctx
        .zip(hl_proof.as_ref())
        .is_some_and(|((_, hl_submit), hl_p)| {
            matches!(hl_submit, HlSubmitOutcome::DefinitiveRejected { .. })
                && hl_p.filled_qty == Decimal::ZERO
        });
    Ok(FinalizedIntentResult {
        hl_rejected,
        arc_proof,
        hl_proof,
    })
}

async fn handle_canary_shutdown(
    sig: &str,
    handles: &LiveHandles,
    cfg: &ArcusXyzBasisConfig,
    journal: &BasisJournal,
    telemetry: Option<&TelemetrySink>,
    dms_supervisor: Option<&mut CancelLeaseSupervisor>,
) -> Result<()> {
    let cancel_res = handles
        .arc_trading
        .cancel_all_confirmed(Some(handles.arc_market.market_id))
        .await;
    let dms_disarm_err = if cfg.require_arcus_cancel_lease
        && let Some(supervisor) = dms_supervisor
    {
        disarm_dms_lease(handles, supervisor).await.err()
    } else {
        None
    };
    let open_orders_res = retry_with_backoff(
        RECONCILE_MAX_ATTEMPTS,
        RECONCILE_BASE_BACKOFF_MS,
        || async {
            let win = HistoryWindow::default();
            let (arc_open, hl_open) = tokio::try_join!(
                handles.arc_info.open_orders(&handles.arc_account, &win),
                handles
                    .hl_info
                    .open_orders_for_dex(&handles.hl_account, &cfg.hl_dex),
            )?;
            Ok((arc_open.len(), hl_open.len()))
        },
    )
    .await;
    let rec_res = reconcile_both_venues_with_retry(handles, cfg)
        .await
        .map(|snap| (snap.inv_arc, snap.inv_xyz));

    let mut disp = classify_shutdown(cancel_res.is_ok(), open_orders_res, rec_res);
    if let Some(err) = dms_disarm_err
        && matches!(disp, ShutdownDisposition::Clean)
    {
        disp = ShutdownDisposition::CancelUnknown {
            cancel_ok: true,
            open_orders_arcus: Some(0),
            open_orders_hl: Some(0),
            inv_arc: Some(Decimal::ZERO),
            inv_xyz: Some(Decimal::ZERO),
            detail: format!("dms_disarm_failed: {err:#}"),
        };
    }
    let now_ms = unix_ms()?;
    let res = match disp {
        ShutdownDisposition::Clean => {
            println!(
                "{}",
                json!({
                    "mode": "canary_shutdown",
                    "signal": sig,
                    "shutdown_outcome": "clean",
                    "cancel_ok": true,
                    "open_orders_arcus": 0,
                    "open_orders_hl": 0,
                    "inv_arc": "0",
                    "inv_xyz": "0",
                    "terminal_flat": true,
                })
            );
            journal.append(&BasisJournalEvent::CleanShutdown { journal_ms: now_ms })?;
            Ok(())
        }
        ShutdownDisposition::ResidualPosition { inv_arc, inv_xyz } => {
            println!(
                "{}",
                json!({
                    "mode": "canary_shutdown",
                    "signal": sig,
                    "shutdown_outcome": "residual_position",
                    "cancel_ok": true,
                    "open_orders_arcus": 0,
                    "open_orders_hl": 0,
                    "inv_arc": inv_arc.to_string(),
                    "inv_xyz": inv_xyz.to_string(),
                    "terminal_flat": false,
                })
            );
            journal.append(&BasisJournalEvent::ShutdownUnverified {
                reason: "residual_position".into(),
                cancel_ok: true,
                open_orders_arcus: Some(0),
                open_orders_hl: Some(0),
                inv_arc: Some(inv_arc),
                inv_xyz: Some(inv_xyz),
                journal_ms: now_ms,
            })?;
            Err(anyhow::anyhow!(
                "shutdown left residual positions (inv_arc={inv_arc}, inv_xyz={inv_xyz}) after {sig}"
            ))
        }
        ShutdownDisposition::OpenOrdersRemaining {
            open_orders_arcus,
            open_orders_hl,
            inv_arc,
            inv_xyz,
        } => {
            println!(
                "{}",
                json!({
                    "mode": "canary_shutdown",
                    "signal": sig,
                    "shutdown_outcome": "open_orders_remaining",
                    "cancel_ok": true,
                    "open_orders_arcus": open_orders_arcus,
                    "open_orders_hl": open_orders_hl,
                    "inv_arc": inv_arc.map(|v| v.to_string()),
                    "inv_xyz": inv_xyz.map(|v| v.to_string()),
                    "terminal_flat": false,
                })
            );
            journal.append(&BasisJournalEvent::ShutdownUnverified {
                reason: "open_orders_remaining".into(),
                cancel_ok: true,
                open_orders_arcus: Some(open_orders_arcus),
                open_orders_hl: Some(open_orders_hl),
                inv_arc,
                inv_xyz,
                journal_ms: now_ms,
            })?;
            Err(anyhow::anyhow!(
                "shutdown observed remaining open orders (arcus={open_orders_arcus}, hl={open_orders_hl}) after {sig}"
            ))
        }
        ShutdownDisposition::CancelUnknown {
            cancel_ok,
            open_orders_arcus,
            open_orders_hl,
            inv_arc,
            inv_xyz,
            detail,
        } => {
            println!(
                "{}",
                json!({
                    "mode": "canary_shutdown",
                    "signal": sig,
                    "shutdown_outcome": "cancel_unknown",
                    "cancel_ok": cancel_ok,
                    "open_orders_arcus": open_orders_arcus,
                    "open_orders_hl": open_orders_hl,
                    "inv_arc": inv_arc.map(|v| v.to_string()),
                    "inv_xyz": inv_xyz.map(|v| v.to_string()),
                    "terminal_flat": false,
                    "detail": detail,
                })
            );
            journal.append(&BasisJournalEvent::ShutdownUnverified {
                reason: "cancel_unknown".into(),
                cancel_ok,
                open_orders_arcus,
                open_orders_hl,
                inv_arc,
                inv_xyz,
                journal_ms: now_ms,
            })?;
            Err(anyhow::anyhow!(
                "shutdown could not prove clean cancel/flat state after {sig}: {detail}"
            ))
        }
    };
    if let Some(sink) = telemetry {
        let _ = sink.stopped().await;
    }
    res
}

#[allow(clippy::too_many_arguments)]
fn emit_basis_snapshot(
    sink: Option<&TelemetrySink>,
    cfg: &ArcusXyzBasisConfig,
    session_eq: f64,
    session_start_equity: f64,
    daily_loss: &DailyLossGuard,
    engine: &ArcusXyzBasisEngine,
    arc_snap: &ArcusBookSnapshot,
    lease_ok: bool,
    force_halt: bool,
) {
    let Some(sink) = sink else {
        return;
    };
    let mid = ((arc_snap.bid_px + arc_snap.ask_px) * Decimal::new(5, 1))
        .to_f64()
        .unwrap_or(0.0);
    let spread_bps = if mid > 0.0 {
        (arc_snap.ask_px - arc_snap.bid_px)
            .to_f64()
            .map(|diff| diff / mid * 10_000.0)
            .unwrap_or(0.0)
    } else {
        0.0
    };
    let risk_scale = daily_loss.risk_scale();
    let defense_regime = if force_halt || risk_scale <= 0.0 || engine.residual_blocked().is_some() {
        "halt"
    } else if risk_scale < 1.0 || (cfg.require_arcus_cancel_lease && !lease_ok) {
        "reduce_only"
    } else {
        "normal"
    };
    sink.snapshot(StrategySnapshot {
        equity: session_eq,
        session_start_equity,
        daily_loss: Some(daily_loss.snapshot()),
        exchange_position: engine.inv_arc().to_f64().unwrap_or(0.0),
        confirmed_position: (engine.inv_arc() + engine.inv_xyz())
            .to_f64()
            .unwrap_or(0.0),
        mid,
        mark_source: Some("local_book"),
        mark_sampled_ms: Some(arc_snap.receipt_ms),
        mark_feed_ms: Some(arc_snap.source_ms),
        spread_bps,
        defense_regime: Some(defense_regime),
        ..StrategySnapshot::default()
    });
}

#[allow(clippy::too_many_arguments)]
async fn recover_cancel_lease(
    handles: &LiveHandles,
    cfg: &ArcusXyzBasisConfig,
    engine: &mut ArcusXyzBasisEngine,
    basis: &mut EquityBasis,
    supervisor: &mut CancelLeaseSupervisor,
    session_eq: &mut f64,
    daily_loss: &mut DailyLossGuard,
) -> Result<()> {
    handles
        .arc_trading
        .cancel_all_confirmed(Some(handles.arc_market.market_id))
        .await
        .map_err(|e| tag_venue_err(BudgetVenue::Arcus, e))
        .context("cancel all Arcus orders during lease recovery")?;
    let win = HistoryWindow::default();
    let arc_open = handles
        .arc_info
        .open_orders(&handles.arc_account, &win)
        .await
        .map_err(|e| tag_venue_err(BudgetVenue::Arcus, e))
        .context("verify Arcus open orders cleared during lease recovery")?;
    ensure!(
        arc_open.is_empty(),
        "Arcus still has {} open order(s) during CancelLease recovery",
        arc_open.len()
    );
    let v = valuation(handles, cfg).await?;
    v.verify_positions(engine.inv_arc(), engine.inv_xyz())?;
    *session_eq = basis.equity(v.account.hl_equity, v.mid())?.0;
    daily_loss.check(*session_eq, utc_day_now())?;
    supervisor.mark_reconciled(ARCUS_DMS_TRACK_ID)?;
    renew_dms_lease(handles, supervisor, utc_day_now())
        .await
        .map_err(|e| tag_venue_err(BudgetVenue::Arcus, e))?;
    Ok(())
}

/// Both signing paths finish before the caller receives anything it can dispatch.
async fn prepare_pair<H>(
    arc: &ArcusTrading,
    market: &ArcusMarket,
    order: LimitOrder<'_>,
    prepare_hedge: impl Future<Output = Result<H>>,
) -> Result<(arcus::PreparedLimit, H)> {
    let primary = arc.prepare_limit(market, order)?;
    Ok((primary, prepare_hedge.await?))
}

#[allow(clippy::too_many_arguments)]
async fn verify_and_mark_valuation(
    handles: &LiveHandles,
    cfg: &ArcusXyzBasisConfig,
    journal: &BasisJournal,
    telemetry: Option<&TelemetrySink>,
    engine: &ArcusXyzBasisEngine,
    basis: &EquityBasis,
    daily_loss: &mut DailyLossGuard,
    v: &Valuation,
    session_eq: &mut f64,
    session_start_equity: f64,
    lease_ok: bool,
    halt_gate: Option<&mut PersistentHaltGate>,
) -> Result<()> {
    let halt_reason = if let Err(err) = v.verify_positions(engine.inv_arc(), engine.inv_xyz()) {
        Some(("position_mismatch", err))
    } else {
        match basis.equity(v.account.hl_equity, v.mid()) {
            Ok((eq, _, _)) => {
                *session_eq = eq;
                daily_loss
                    .check(*session_eq, utc_day_now())
                    .err()
                    .map(|err| ("daily_loss_breached", err))
            }
            Err(err) => Some(("valuation_error", err)),
        }
    };
    if let Some((reason, err)) = halt_reason {
        if reason == "daily_loss_breached"
            && let Some(gate) = halt_gate
        {
            let now_ms = unix_ms().unwrap_or(0) as i64;
            let _ = gate.record_sticky_breach(now_ms, format!("daily_loss_breached: {err:#}"));
        }
        emit_basis_snapshot(
            telemetry,
            cfg,
            *session_eq,
            session_start_equity,
            daily_loss,
            engine,
            &v.arc,
            lease_ok,
            true,
        );
        let _ = handle_canary_shutdown(reason, handles, cfg, journal, telemetry, None).await;
        return Err(err);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn record_poll_error(
    consecutive_poll_errors: &mut u32,
    err: &anyhow::Error,
    now_ms: u64,
    handles: &LiveHandles,
    cfg: &ArcusXyzBasisConfig,
    journal: &BasisJournal,
    telemetry: Option<&TelemetrySink>,
    halt_gate: Option<&mut PersistentHaltGate>,
) -> Result<()> {
    *consecutive_poll_errors = consecutive_poll_errors.saturating_add(1);
    eprintln!(
        "{}",
        json!({
            "mode": "canary_warn",
            "event": "book_poll_error",
            "ms": now_ms,
            "reason": classify_poll_error(err),
            "consecutive_poll_errors": *consecutive_poll_errors,
        })
    );
    if *consecutive_poll_errors >= MAX_CONSECUTIVE_POLL_ERRORS {
        if let Some(gate) = halt_gate {
            let _ = gate.record_sticky_breach(
                now_ms as i64,
                format!("consecutive_poll_errors: {}", *consecutive_poll_errors),
            );
        }
        let _ = handle_canary_shutdown(
            "consecutive_poll_errors",
            handles,
            cfg,
            journal,
            telemetry,
            None,
        )
        .await;
        bail!(
            "aborting canary after {} consecutive book poll errors",
            *consecutive_poll_errors
        );
    }
    Ok(())
}

fn classify_intent(action: &BasisAction) -> Option<OrderIntentClass> {
    match action {
        BasisAction::Hold { .. } | BasisAction::HaltAndFlatten { .. } => None,
        BasisAction::EnterPairIoc { .. } => Some(OrderIntentClass::RiskIncreasingEntry),
        BasisAction::ExitPairIoc { .. } => Some(OrderIntentClass::ReduceOnlyExit),
        BasisAction::HedgeResidualXyz { .. } | BasisAction::EmergencyReduceArcus { .. } => {
            Some(OrderIntentClass::EmergencyHedge)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DualBudgetOutcome {
    Allow,
    SkipEntry {
        venue: &'static str,
        decision: BudgetDecision,
    },
    HaltRequired {
        venue: &'static str,
    },
}

#[cfg(test)]
fn admit_dual_venue_intent(
    arcus_budget: &mut VenueOrderBudget,
    hl_budget: &mut VenueOrderBudget,
    now_ms: u64,
    class: OrderIntentClass,
) -> DualBudgetOutcome {
    let arc_dec = arcus_budget.admit(now_ms, class, 1);
    let hl_dec = hl_budget.admit(now_ms, class, 1);
    if arc_dec.is_halted() {
        return DualBudgetOutcome::HaltRequired { venue: "arcus" };
    }
    if hl_dec.is_halted() {
        return DualBudgetOutcome::HaltRequired { venue: "hl" };
    }
    if !arc_dec.is_allowed() {
        return DualBudgetOutcome::SkipEntry {
            venue: "arcus",
            decision: arc_dec,
        };
    }
    if !hl_dec.is_allowed() {
        return DualBudgetOutcome::SkipEntry {
            venue: "hl",
            decision: hl_dec,
        };
    }
    DualBudgetOutcome::Allow
}

fn is_arcus_rate_limit(res: &Result<ArcusOrderReceipt>, outcome: &ArcusSubmitOutcome) -> bool {
    let err_matches = res
        .as_ref()
        .err()
        .is_some_and(|err| looks_like_rate_limit_error(&format!("{err:#}")));
    let outcome_matches = match outcome {
        ArcusSubmitOutcome::GatewayRejected { reason, .. }
        | ArcusSubmitOutcome::HardRejected { reason }
        | ArcusSubmitOutcome::Ambiguous { reason } => looks_like_rate_limit_error(reason),
        ArcusSubmitOutcome::GatewayAccepted { .. } => false,
    };
    err_matches || outcome_matches
}

fn is_hl_rate_limit(res: &Result<Vec<HlExecutionStatus>>, outcome: &HlSubmitOutcome) -> bool {
    let err_matches = res
        .as_ref()
        .err()
        .is_some_and(|err| looks_like_rate_limit_error(&format!("{err:#}")));
    let outcome_matches = match outcome {
        HlSubmitOutcome::DefinitiveRejected { reason } | HlSubmitOutcome::Ambiguous { reason } => {
            looks_like_rate_limit_error(reason)
        }
        HlSubmitOutcome::FilledAck { .. }
        | HlSubmitOutcome::CanceledAck
        | HlSubmitOutcome::UnexpectedResting { .. } => false,
    };
    err_matches || outcome_matches
}

fn build_multi_bucket_order_budget(cfg: &ArcusXyzBasisConfig) -> Result<MultiBucketOrderBudget> {
    let cap = cfg
        .shared_quota
        .capacity
        .unwrap_or(DEFAULT_SHARED_QUOTA_CAPACITY);
    let mut arcus_budget = VenueOrderBudget::new(cfg.order_budget)?;
    if let Some(ref path) = cfg.shared_quota.arcus_ledger_path {
        arcus_budget = arcus_budget.with_shared_backing(SharedQuotaBacking::open(path, cap)?);
    }
    let mut hl_budget = VenueOrderBudget::new(cfg.order_budget)?;
    if let Some(ref path) = cfg.shared_quota.hl_ledger_path {
        hl_budget = hl_budget.with_shared_backing(SharedQuotaBacking::open(path, cap)?);
    }
    Ok(MultiBucketOrderBudget::new()
        .with_pool("arcus", BudgetPool::SlidingWindow(arcus_budget))
        .with_pool("hl", BudgetPool::SlidingWindow(hl_budget)))
}

fn linked_pairs_for_action(action: &BasisAction) -> Vec<LinkedLimitWeightPair> {
    match action {
        BasisAction::EnterPairIoc { .. } | BasisAction::ExitPairIoc { .. } => vec![
            LinkedLimitWeightPair::unit("arcus"),
            LinkedLimitWeightPair::unit("hl"),
        ],
        BasisAction::EmergencyReduceArcus { .. } => {
            vec![LinkedLimitWeightPair::unit("arcus")]
        }
        BasisAction::HedgeResidualXyz { .. } => {
            vec![LinkedLimitWeightPair::unit("hl")]
        }
        BasisAction::Hold { .. } | BasisAction::HaltAndFlatten { .. } => Vec::new(),
    }
}

fn admit_multi_bucket_intent(
    budget: &mut MultiBucketOrderBudget,
    now_ms: u64,
    class: OrderIntentClass,
    pairs: &[LinkedLimitWeightPair],
) -> DualBudgetOutcome {
    let decision = budget.admit_linked(now_ms, class, pairs);
    if class.is_exempt() {
        return DualBudgetOutcome::Allow;
    }
    for pair in pairs {
        if budget
            .pool(&pair.limit_id)
            .is_some_and(BudgetPool::is_halted)
        {
            let venue = if pair.limit_id == "arcus" {
                "arcus"
            } else {
                "hl"
            };
            return DualBudgetOutcome::HaltRequired { venue };
        }
    }
    if decision.is_halted() {
        return DualBudgetOutcome::HaltRequired { venue: "arcus" };
    }
    if !decision.is_allowed() {
        let mut blocking_venue = "arcus";
        for pair in pairs {
            if let Some(pool) = budget.pool_mut(&pair.limit_id)
                && !pool.admit(now_ms, class, pair.weight).is_allowed()
            {
                blocking_venue = if pair.limit_id == "arcus" {
                    "arcus"
                } else {
                    "hl"
                };
                break;
            }
        }
        return DualBudgetOutcome::SkipEntry {
            venue: blocking_venue,
            decision,
        };
    }
    DualBudgetOutcome::Allow
}

fn budget_pool_id(venue: BudgetVenue) -> &'static str {
    match venue {
        BudgetVenue::Arcus => "arcus",
        BudgetVenue::Hl => "hl",
    }
}

fn record_multi_bucket_rate_limit(
    venue: BudgetVenue,
    source: &'static str,
    now_ms: u64,
    budget: &mut MultiBucketOrderBudget,
) -> bool {
    let halted = budget
        .record_rate_limit(now_ms, budget_pool_id(venue), None)
        .unwrap_or(true);
    eprintln!(
        "{}",
        json!({
            "mode": if halted { "canary_error" } else { "canary_warn" },
            "event": venue.label(),
            "source": source,
            "ms": now_ms,
            "halted": halted,
        })
    );
    halted
}

fn update_multi_bucket_submit_budget(
    venue: BudgetVenue,
    source: &'static str,
    now_ms: u64,
    submit_ok: bool,
    rate_limited: bool,
    order_rate_limited_flag: &mut bool,
    budget: &mut MultiBucketOrderBudget,
) -> bool {
    if rate_limited {
        *order_rate_limited_flag = true;
        record_multi_bucket_rate_limit(venue, source, now_ms, budget)
    } else {
        if submit_ok {
            *order_rate_limited_flag = false;
            let _ = budget.record_success(budget_pool_id(venue));
        }
        false
    }
}

fn action_to_risk_intent(action: &BasisAction) -> Option<ExecutionIntentKind> {
    match action {
        BasisAction::Hold { .. } | BasisAction::HaltAndFlatten { .. } => None,
        BasisAction::EnterPairIoc { .. } => Some(ExecutionIntentKind::RiskIncreasingEntry),
        BasisAction::ExitPairIoc { .. } => Some(ExecutionIntentKind::ReduceOnlyExit),
        BasisAction::HedgeResidualXyz { .. } | BasisAction::EmergencyReduceArcus { .. } => {
            Some(ExecutionIntentKind::EmergencyHedge)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate_pretrade_risk_for_action(
    pipeline: &mut PreTradeRiskPipeline,
    action: &BasisAction,
    inv_arc: Decimal,
    inv_xyz: Decimal,
    since_start: Duration,
    daily_loss_breached: bool,
    dms_valid: bool,
    rate_budget_allowed: bool,
    reduce_only_active: bool,
) -> RiskVerdict {
    if reduce_only_active {
        pipeline.set_defensive_mode(DefensiveMode::ReduceOnly);
    } else if pipeline.defensive_mode() == DefensiveMode::ReduceOnly {
        pipeline.reset_defensive_mode_if_unfaulted(DefensiveMode::Normal);
    }
    let Some(intent) = action_to_risk_intent(action) else {
        return RiskVerdict::Allowed;
    };
    let projected_exposure_usd = match action {
        BasisAction::EnterPairIoc {
            qty,
            arcus_limit_px,
            xyz_limit_px,
            ..
        } => {
            let ref_px = (*arcus_limit_px).max(*xyz_limit_px).to_f64().unwrap_or(0.0);
            (inv_arc.abs().max(inv_xyz.abs()) + *qty)
                .to_f64()
                .unwrap_or(f64::INFINITY)
                * ref_px
        }
        _ => 0.0,
    };
    pipeline.evaluate(&RiskCheckInput {
        intent,
        monotonic_ns: MonotonicNs(u64::try_from(since_start.as_nanos()).unwrap_or(u64::MAX)),
        projected_exposure_usd,
        daily_loss_breached,
        dms_valid,
        rate_budget_allowed,
    })
}

#[derive(Debug, Clone)]
struct PendingMarkoutRecord {
    record: ImplementationShortfallRecord,
    leg1_is_buy: bool,
    leg1_fill_px: Option<Decimal>,
    leg2_fill_px: Option<Decimal>,
    fill_ms: u64,
}

fn emit_is_record(record: &ImplementationShortfallRecord) {
    println!(
        "{}",
        json!({
            "mode": "cycle_is",
            "event": "implementation_shortfall",
            "shortfall": record,
        })
    );
}

fn flush_due_markouts(
    pending: &mut VecDeque<PendingMarkoutRecord>,
    now_ms: u64,
    arc_mid: Decimal,
    hl_mid: Decimal,
) {
    let mut keep = VecDeque::new();
    while let Some(mut item) = pending.pop_front() {
        let elapsed = now_ms.saturating_sub(item.fill_ms);
        let (l1_mid, l2_mid) = match item.record.leg1_venue {
            BasisVenue::Arcus => (arc_mid, hl_mid),
            BasisVenue::Hyperliquid => (hl_mid, arc_mid),
        };
        if elapsed >= 100 && item.record.markout_100ms_bps.is_none() {
            item.record.record_markout(
                100,
                item.leg1_is_buy,
                item.leg1_fill_px,
                item.leg2_fill_px,
                l1_mid,
                l2_mid,
            );
        }
        if elapsed >= 500 && item.record.markout_500ms_bps.is_none() {
            item.record.record_markout(
                500,
                item.leg1_is_buy,
                item.leg1_fill_px,
                item.leg2_fill_px,
                l1_mid,
                l2_mid,
            );
        }
        if elapsed >= 5_000 {
            if item.record.markout_5000ms_bps.is_none() {
                item.record.record_markout(
                    5_000,
                    item.leg1_is_buy,
                    item.leg1_fill_px,
                    item.leg2_fill_px,
                    l1_mid,
                    l2_mid,
                );
            }
            println!(
                "{}",
                json!({
                    "mode": "cycle_is",
                    "event": "implementation_shortfall_markout",
                    "intent_id": item.record.intent_id,
                    "markout_100ms_bps": item.record.markout_100ms_bps,
                    "markout_500ms_bps": item.record.markout_500ms_bps,
                    "markout_5000ms_bps": item.record.markout_5000ms_bps,
                    "total_shortfall_bps": item.record.total_shortfall_bps,
                })
            );
        } else {
            keep.push_back(item);
        }
    }
    *pending = keep;
}

#[allow(clippy::too_many_arguments)]
async fn halt_canary_on_budget(
    reason: &'static str,
    handles: &LiveHandles,
    cfg: &ArcusXyzBasisConfig,
    journal: &BasisJournal,
    telemetry: Option<&TelemetrySink>,
    last_arc_snap: Option<&ArcusBookSnapshot>,
    session_eq: f64,
    session_start_equity: f64,
    daily_loss: &DailyLossGuard,
    engine: &ArcusXyzBasisEngine,
    lease_ok: bool,
    dms_supervisor: Option<&mut CancelLeaseSupervisor>,
) -> anyhow::Error {
    if let Some(arc_snap) = last_arc_snap {
        emit_basis_snapshot(
            telemetry,
            cfg,
            session_eq,
            session_start_equity,
            daily_loss,
            engine,
            arc_snap,
            lease_ok,
            true,
        );
    }
    let _ = handle_canary_shutdown(reason, handles, cfg, journal, telemetry, dms_supervisor).await;
    anyhow::anyhow!("aborting canary: {reason}")
}

async fn verify_single_leg_terminal(
    handles: &LiveHandles,
    cfg: &ArcusXyzBasisConfig,
    intent_id: &str,
    arc_ctx: Option<(&ArcusLegIntent, &ArcusSubmitOutcome)>,
    hl_ctx: Option<(&HlLegIntent, &HlSubmitOutcome)>,
) -> Result<(
    Option<VerifiedLegTerminal>,
    Option<VerifiedLegTerminal>,
    VenueSnapshot,
)> {
    for attempt in 0..RECONCILE_MAX_ATTEMPTS {
        match verify_intent_round(handles, cfg, arc_ctx, hl_ctx).await {
            Ok(Some(res)) => return Ok(res),
            Ok(None) if attempt + 1 < RECONCILE_MAX_ATTEMPTS => {}
            Ok(None) => {
                bail!(
                    "authoritative Leg 1 reconciliation remained non-terminal for {intent_id}; keeping restart barrier armed"
                );
            }
            Err(err) => {
                let err_msg = err.to_string();
                let is_fatal_verify = hl_ctx
                    .is_some_and(|(_, hl_submit)| is_fatal_verify_error(hl_submit, &err_msg))
                    || arc_ctx.is_some()
                        && is_fatal_verify_error(&HlSubmitOutcome::CanceledAck, &err_msg);
                if is_fatal_verify || attempt + 1 >= RECONCILE_MAX_ATTEMPTS {
                    return Err(err);
                }
            }
        }
        let shift = u32::try_from(attempt.min(5)).unwrap_or(5);
        let delay_ms = RECONCILE_BASE_BACKOFF_MS.saturating_mul(1_u64 << shift);
        if delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
    }
    bail!("missing resolved authoritative Leg 1 proof for {intent_id}")
}

async fn run_canary_live(config_path: &Path, env_path: &Path) -> Result<()> {
    let stop = StopLatch::install()?;
    let cfg = load_config(config_path)?;
    cfg.validate_canary_caps()?;
    let shutdown = registered_shutdown()?;
    tokio::pin!(shutdown);
    let journal = BasisJournal::open_and_check_restart(cfg.journal_path.clone())?;
    let guard_lock_path = append_path_suffix(&cfg.daily_loss_state_path, ".lock");
    let _guard_lock = aleph_tx::strategy::arcus_xyz_basis::lock_state_file(&guard_lock_path)?;
    let handles = load_and_preflight(&cfg, env_path, true).await?;
    let binding = risk::StateBinding::check(&cfg, &handles.scopes)?;
    journal.append(&BasisJournalEvent::SessionStart {
        network: cfg.network.clone(),
        arcus_symbol: cfg.arcus_symbol.clone(),
        hl_coin: cfg.hl_coin.clone(),
        dry_run: cfg.dry_run,
        journal_ms: unix_ms()?,
    })?;

    let mut basis = EquityBasis::restore(&cfg, &handles.scopes, handles.hl_equity)?;
    let mut session_eq = basis.equity(handles.hl_equity, Decimal::ZERO)?.0;
    let session_start_equity = session_eq;
    let today = utc_day_now();
    let mut halt_gate = PersistentHaltGate::open(Some(effective_halt_state_path(&cfg)))?;
    let init_ms = unix_ms()?;
    let mut daily_loss = DailyLossGuard::open(
        Some(cfg.daily_loss_state_path.clone()),
        cfg.daily_loss_limit_pct,
        session_eq.max(f64::MIN_POSITIVE),
        today,
    )?;
    enforce_rts6_startup_gates(
        &cfg,
        &mut daily_loss,
        &mut halt_gate,
        session_eq,
        today,
        init_ms as i64,
    )?;
    if let Some(binding) = binding {
        binding.record()?;
    }
    let telemetry = TelemetrySink::from_env(&SessionInfo {
        session_id: format!("arcus-xyz-{}-{}", cfg.arcus_symbol, unix_ms()?),
        network: cfg.network.clone(),
        exchange: "arcus_xyz_basis".into(),
        symbol: cfg.arcus_symbol.clone(),
        market_id: u64::from(handles.arc_market.market_id),
        account: i64::from(handles.arc_account_index),
        hedge_account: Some(handles.hl_account.clone()),
    });
    let mut last_snapshot_at = Instant::now() - Duration::from_secs(5);

    let mut dms_supervisor = build_dms_supervisor(&cfg, &handles, today)?;
    if cfg.require_arcus_cancel_lease {
        renew_dms_lease(&handles, &mut dms_supervisor, today).await?;
    }

    let mut engine = ArcusXyzBasisEngine::new(cfg.clone())?;
    engine.set_constraints(VenueOrderConstraints::from_markets(
        &handles.arc_market,
        &handles.hl_market.asset,
    )?);
    let hl_eq_init = handles.hl_equity.to_f64().unwrap_or(0.0);
    let arc_eq_init = handles.arc_equity.to_f64().unwrap_or(0.0);
    let mut dynamic_max_notional_usd =
        update_dynamic_equity_cap(&mut engine, &cfg, arc_eq_init, hl_eq_init);
    if dynamic_max_notional_usd <= 0.0 {
        eprintln!(
            "{{\"mode\":\"canary_info\",\"event\":\"exit_only_dynamic_cap\",\"dynamic_max_notional_usd\":0.0}}"
        );
    }
    let mut mtm_store = MtmStopStore::open(&cfg);
    if let Some(stop) = mtm_store.load()? {
        engine.restore_mtm_stop(stop);
    }
    if engine.update_mtm_equity(session_eq) {
        persist_mtm_stop(&engine, &mut mtm_store)?;
        let reason = format!("mtm_equity_stop_loss_at_startup: session_eq={session_eq:.4}");
        halt_gate.record_sticky_breach(init_ms as i64, reason.clone())?;
        bail!("{reason}");
    }
    persist_mtm_stop(&engine, &mut mtm_store)?;
    engine.reconcile_positions(handles.inv_arc, handles.inv_xyz, init_ms, init_ms, init_ms);
    let (arc_net, _) = parse_networks(&cfg.network)?;
    let mut corp_tracker =
        CorporateActionTracker::new(corporate_action_http_client()?, arc_net.base_url(), &cfg);
    if let Err(err) = corp_tracker
        .poll_once(&cfg, &mut engine, init_ms as i64)
        .await
    {
        eprintln!(
            "{}",
            json!({
                "mode": "canary_warn",
                "event": "corporate_actions_poll_error",
                "ms": init_ms,
                "error": err.to_string(),
            })
        );
        if cfg.corporate_actions.fail_closed_on_fetch_error {
            let _ = halt_gate.record_sticky_breach(
                init_ms as i64,
                format!("corporate_actions_fetch_failed: {err:#}"),
            );
            let _ = handle_canary_shutdown(
                "corporate_actions_fetch_failed",
                &handles,
                &cfg,
                &journal,
                telemetry.as_ref(),
                Some(&mut dms_supervisor),
            )
            .await;
            return Err(err);
        }
    }
    if let Some(guard) = engine.corporate_action() {
        eprintln!(
            "{}",
            json!({
                "mode": "canary_warn",
                "event": "corporate_action_guard_active",
                "ms": init_ms,
                "symbol": guard.symbol,
                "action_kind": guard.action_kind,
                "announced_at_ms": guard.announced_at_ms,
                "force_flat_at_ms": guard.force_flat_at_ms,
            })
        );
    }

    let process_started = Instant::now();
    let mut risk_pipeline =
        PreTradeRiskPipeline::new(cfg.max_notional_usd.min(cfg.canary_max_total_notional_usd))?;
    let mut consecutive_poll_errors: u32 = 0;
    let mut consecutive_lease_errors: u32 = 0;
    let mut consecutive_residual_rejects: u32 = 0;
    let mut last_arc_snap: Option<ArcusBookSnapshot> = None;
    let mut cached_account: Option<(VenueSnapshot, Instant)> = None;
    let mut order_budget = build_multi_bucket_order_budget(&cfg)?;
    let mut arcus_order_rate_limited = false;
    let mut hl_order_rate_limited = false;
    let mut shm_feed = ShmBookFeed::try_open(&cfg);
    let mut pending_markouts: VecDeque<PendingMarkoutRecord> = VecDeque::new();

    loop {
        if let Some(sig) = shutdown
            .as_mut()
            .now_or_never()
            .or_else(|| stop.requested().then_some("stop_requested"))
        {
            handle_canary_shutdown(
                sig,
                &handles,
                &cfg,
                &journal,
                telemetry.as_ref(),
                Some(&mut dms_supervisor),
            )
            .await?;
            break;
        }
        if cfg.require_arcus_cancel_lease {
            let now_mono = Instant::now();
            let now_day = utc_day_now();
            if dms_supervisor.needs_renewal(ARCUS_DMS_TRACK_ID, now_mono) {
                match renew_dms_lease(&handles, &mut dms_supervisor, now_day).await {
                    Ok(()) => consecutive_lease_errors = 0,
                    Err(err) => {
                        let err_msg = format!("{err:#}");
                        if looks_like_rate_limit_error(&err_msg) {
                            let rl_ms = unix_ms()?;
                            arcus_order_rate_limited = true;
                            if record_multi_bucket_rate_limit(
                                BudgetVenue::Arcus,
                                "cancel_lease_renew",
                                rl_ms,
                                &mut order_budget,
                            ) {
                                return Err(halt_canary_on_budget(
                                    "arcus_rate_limited",
                                    &handles,
                                    &cfg,
                                    &journal,
                                    telemetry.as_ref(),
                                    last_arc_snap.as_ref(),
                                    session_eq,
                                    session_start_equity,
                                    &daily_loss,
                                    &engine,
                                    false,
                                    Some(&mut dms_supervisor),
                                )
                                .await);
                            }
                        } else {
                            eprintln!(
                                "{}",
                                json!({
                                    "mode": "canary_warn",
                                    "event": "cancel_lease_renew_failed",
                                    "error": err.to_string(),
                                })
                            );
                        }
                    }
                }
            }
            if matches!(
                dms_supervisor.status(ARCUS_DMS_TRACK_ID, Instant::now(), utc_day_now()),
                Some(
                    DmsTrackStatus::RequiresReconciliation | DmsTrackStatus::DailyFireLimitReached
                )
            ) {
                if let Some(prev_snap) = &last_arc_snap {
                    emit_basis_snapshot(
                        telemetry.as_ref(),
                        &cfg,
                        session_eq,
                        session_start_equity,
                        &daily_loss,
                        &engine,
                        prev_snap,
                        false,
                        false,
                    );
                }
                match recover_cancel_lease(
                    &handles,
                    &cfg,
                    &mut engine,
                    &mut basis,
                    &mut dms_supervisor,
                    &mut session_eq,
                    &mut daily_loss,
                )
                .await
                {
                    Ok(()) => {
                        cached_account = None;
                        consecutive_lease_errors = 0;
                        eprintln!(
                            "{}",
                            json!({
                                "mode": "canary_info",
                                "event": "cancel_lease_recovered",
                            })
                        );
                    }
                    Err(err) => {
                        if daily_loss.risk_scale() <= 0.0 {
                            if let Some(prev_snap) = &last_arc_snap {
                                emit_basis_snapshot(
                                    telemetry.as_ref(),
                                    &cfg,
                                    session_eq,
                                    session_start_equity,
                                    &daily_loss,
                                    &engine,
                                    prev_snap,
                                    false,
                                    true,
                                );
                            }
                            let _ = handle_canary_shutdown(
                                "daily_loss_breached",
                                &handles,
                                &cfg,
                                &journal,
                                telemetry.as_ref(),
                                Some(&mut dms_supervisor),
                            )
                            .await;
                            return Err(err);
                        }
                        let err_msg = format!("{err:#}");
                        let is_rl = looks_like_rate_limit_error(&err_msg);
                        let rl_venue = if is_rl {
                            let v = venue_from_error(&err).unwrap_or(BudgetVenue::Arcus);
                            let rl_ms = unix_ms()?;
                            match v {
                                BudgetVenue::Arcus => arcus_order_rate_limited = true,
                                BudgetVenue::Hl => hl_order_rate_limited = true,
                            }
                            if record_multi_bucket_rate_limit(
                                v,
                                "cancel_lease_recovery",
                                rl_ms,
                                &mut order_budget,
                            ) {
                                return Err(halt_canary_on_budget(
                                    v.label(),
                                    &handles,
                                    &cfg,
                                    &journal,
                                    telemetry.as_ref(),
                                    last_arc_snap.as_ref(),
                                    session_eq,
                                    session_start_equity,
                                    &daily_loss,
                                    &engine,
                                    false,
                                    Some(&mut dms_supervisor),
                                )
                                .await);
                            }
                            Some(v)
                        } else {
                            None
                        };
                        consecutive_lease_errors = consecutive_lease_errors.saturating_add(1);
                        eprintln!(
                            "{}",
                            json!({
                                "mode": "canary_warn",
                                "event": "cancel_lease_recovery_failed",
                                "consecutive_lease_errors": consecutive_lease_errors,
                                "error": if let Some(v) = rl_venue {
                                    v.label().to_owned()
                                } else {
                                    err.to_string()
                                },
                            })
                        );
                        if consecutive_lease_errors >= MAX_CONSECUTIVE_LEASE_RECOVERY_FAILURES {
                            let _ = halt_gate.record_sticky_breach(
                                unix_ms().unwrap_or(0) as i64,
                                format!("cancel_lease_exhausted: {consecutive_lease_errors} consecutive failures"),
                            );
                            if let Some(prev_snap) = &last_arc_snap {
                                emit_basis_snapshot(
                                    telemetry.as_ref(),
                                    &cfg,
                                    session_eq,
                                    session_start_equity,
                                    &daily_loss,
                                    &engine,
                                    prev_snap,
                                    false,
                                    true,
                                );
                            }
                            let _ = handle_canary_shutdown(
                                "cancel_lease_exhausted",
                                &handles,
                                &cfg,
                                &journal,
                                telemetry.as_ref(),
                                Some(&mut dms_supervisor),
                            )
                            .await;
                            bail!(
                                "aborting canary after {consecutive_lease_errors} consecutive CancelLease recovery failures"
                            );
                        }
                    }
                }
            }
        }
        let valuation_result =
            poll_valuation(&handles, &cfg, &mut cached_account, shm_feed.as_mut()).await;
        let eval_now_ms = unix_ms()?;
        let (mut v, account_fresh) = match valuation_result {
            Ok(res) => {
                consecutive_poll_errors = 0;
                if !arcus_order_rate_limited {
                    let _ = order_budget.record_success("arcus");
                }
                if !hl_order_rate_limited {
                    let _ = order_budget.record_success("hl");
                }
                res
            }
            Err(err) => {
                let err_msg = format!("{err:#}");
                if looks_like_rate_limit_error(&err_msg)
                    && let Some(venue) = venue_from_error(&err)
                    && record_multi_bucket_rate_limit(
                        venue,
                        "book_poll",
                        eval_now_ms,
                        &mut order_budget,
                    )
                {
                    let lease_ok_now = !cfg.require_arcus_cancel_lease
                        || dms_supervisor.allows_new_exposure(
                            ARCUS_DMS_TRACK_ID,
                            Instant::now(),
                            utc_day_now(),
                        );
                    let _ = halt_gate.record_halt(
                        eval_now_ms as i64,
                        PersistentHaltGate::classify_error(&err_msg),
                    );
                    return Err(halt_canary_on_budget(
                        venue.label(),
                        &handles,
                        &cfg,
                        &journal,
                        telemetry.as_ref(),
                        last_arc_snap.as_ref(),
                        session_eq,
                        session_start_equity,
                        &daily_loss,
                        &engine,
                        lease_ok_now,
                        Some(&mut dms_supervisor),
                    )
                    .await);
                }
                record_poll_error(
                    &mut consecutive_poll_errors,
                    &err,
                    eval_now_ms,
                    &handles,
                    &cfg,
                    &journal,
                    telemetry.as_ref(),
                    Some(&mut halt_gate),
                )
                .await?;
                tokio::select! {
                    biased;
                    sig = &mut shutdown => {
                        handle_canary_shutdown(
                            sig,
                            &handles,
                            &cfg,
                            &journal,
                            telemetry.as_ref(),
                            Some(&mut dms_supervisor),
                        )
                        .await?;
                        break;
                    }
                    _ = tokio::time::sleep(Duration::from_millis(cfg.poll_interval_ms)) => continue,
                }
            }
        };
        let lease_ok = !cfg.require_arcus_cancel_lease
            || dms_supervisor.allows_new_exposure(
                ARCUS_DMS_TRACK_ID,
                Instant::now(),
                utc_day_now(),
            );
        verify_and_mark_valuation(
            &handles,
            &cfg,
            &journal,
            telemetry.as_ref(),
            &engine,
            &basis,
            &mut daily_loss,
            &v,
            &mut session_eq,
            session_start_equity,
            lease_ok,
            Some(&mut halt_gate),
        )
        .await?;
        let arc_mid_cur = (v.arc.bid_px + v.arc.ask_px) / Decimal::TWO;
        let hl_mid_cur = (v.hl.bbo.bid + v.hl.bbo.ask) / Decimal::TWO;
        flush_due_markouts(&mut pending_markouts, eval_now_ms, arc_mid_cur, hl_mid_cur);
        let (arc_eq_cur, hl_eq_cur) = v.account.leg_equities_usd();
        dynamic_max_notional_usd =
            update_dynamic_equity_cap(&mut engine, &cfg, arc_eq_cur, hl_eq_cur);
        let mtm_breached = engine.update_mtm_equity(session_eq);
        persist_mtm_stop(&engine, &mut mtm_store)?;
        if mtm_breached {
            let _ = halt_gate.record_sticky_breach(
                eval_now_ms as i64,
                format!("mtm_equity_stop_loss: session_eq={session_eq:.4}"),
            );
        }
        last_arc_snap = Some(v.arc.clone());
        if let Err(err) = corp_tracker
            .refresh_if_due(&cfg, &mut engine, eval_now_ms as i64)
            .await
        {
            eprintln!(
                "{}",
                json!({
                    "mode": "canary_warn",
                    "event": "corporate_actions_poll_error",
                    "ms": eval_now_ms,
                    "error": err.to_string(),
                })
            );
            if cfg.corporate_actions.fail_closed_on_fetch_error {
                let _ = halt_gate.record_sticky_breach(
                    eval_now_ms as i64,
                    format!("corporate_actions_fetch_failed: {err:#}"),
                );
                return Err(halt_canary_on_budget(
                    "corporate_actions_fetch_failed",
                    &handles,
                    &cfg,
                    &journal,
                    telemetry.as_ref(),
                    Some(&v.arc),
                    session_eq,
                    session_start_equity,
                    &daily_loss,
                    &engine,
                    lease_ok,
                    Some(&mut dms_supervisor),
                )
                .await);
            }
        }

        let action = engine.on_books(eval_now_ms, &v.arc, &v.hl, v.hl_rx, &daily_loss, lease_ok);
        if let Some(reason) = engine.residual_blocked() {
            let _ = halt_gate.record_sticky_breach(
                eval_now_ms as i64,
                format!("unhedgeable_residual_halt: {reason}"),
            );
            eprintln!(
                "{}",
                json!({
                    "mode": "canary_error",
                    "event": "unhedgeable_residual_halt",
                    "reason": reason,
                    "inv_arc": engine.inv_arc().to_string(),
                    "inv_xyz": engine.inv_xyz().to_string(),
                })
            );
            emit_basis_snapshot(
                telemetry.as_ref(),
                &cfg,
                session_eq,
                session_start_equity,
                &daily_loss,
                &engine,
                &v.arc,
                lease_ok,
                true,
            );
            let _ = handle_canary_shutdown(
                reason,
                &handles,
                &cfg,
                &journal,
                telemetry.as_ref(),
                Some(&mut dms_supervisor),
            )
            .await;
            bail!("aborting canary: unhedgeable residual ({reason})");
        }

        let skip_for_tail_risk = match evaluate_hl_basis_tail_risk(
            eval_now_ms,
            v.account.hl_equity.to_f64().unwrap_or(f64::NAN),
            v.account.hl_margin_used.to_f64().unwrap_or(f64::NAN),
            liquidation_distance_bps(v.account.inv_xyz, v.mid(), v.account.hl_liq_px),
            &cfg.tail_risk,
        ) {
            Err(err) => {
                let _ = halt_gate
                    .record_sticky_breach(eval_now_ms as i64, format!("tail_risk_halt: {err}"));
                eprintln!(
                    "{}",
                    json!({
                        "mode": "canary_error",
                        "event": "tail_risk_halt",
                        "ms": eval_now_ms,
                        "error": err.to_string(),
                    })
                );
                return Err(halt_canary_on_budget(
                    "tail_risk_halt",
                    &handles,
                    &cfg,
                    &journal,
                    telemetry.as_ref(),
                    Some(&v.arc),
                    session_eq,
                    session_start_equity,
                    &daily_loss,
                    &engine,
                    lease_ok,
                    Some(&mut dms_supervisor),
                )
                .await);
            }
            Ok(assess) if assess.action == TailRiskAction::HaltAndFlatten => {
                let _ = halt_gate.record_sticky_breach(
                    eval_now_ms as i64,
                    format!("tail_risk_halt: {:?}", assess.reasons),
                );
                eprintln!(
                    "{}",
                    json!({
                        "mode": "canary_error",
                        "event": "tail_risk_halt",
                        "ms": eval_now_ms,
                        "reasons": assess.reasons,
                        "max_margin_util": assess.max_margin_util,
                        "min_liq_buffer_bps": assess.min_liq_buffer_bps,
                    })
                );
                return Err(halt_canary_on_budget(
                    "tail_risk_halt",
                    &handles,
                    &cfg,
                    &journal,
                    telemetry.as_ref(),
                    Some(&v.arc),
                    session_eq,
                    session_start_equity,
                    &daily_loss,
                    &engine,
                    lease_ok,
                    Some(&mut dms_supervisor),
                )
                .await);
            }
            Ok(assess)
                if assess.action == TailRiskAction::ReduceOnly
                    && matches!(action, BasisAction::EnterPairIoc { .. }) =>
            {
                eprintln!(
                    "{}",
                    json!({
                        "mode": "canary_warn",
                        "event": "entry_tail_risk_blocked",
                        "ms": eval_now_ms,
                        "reasons": assess.reasons,
                        "max_margin_util": assess.max_margin_util,
                        "min_liq_buffer_bps": assess.min_liq_buffer_bps,
                    })
                );
                engine.reconcile_positions(
                    v.account.inv_arc,
                    v.account.inv_xyz,
                    v.arc.receipt_ms,
                    v.hl_rx,
                    eval_now_ms,
                );
                true
            }
            Ok(_) => false,
        };

        let skip_for_adl_delta = match engine.evaluate_adl_delta(eval_now_ms) {
            Err(err) => {
                eprintln!(
                    "{}",
                    json!({
                        "mode": "canary_error",
                        "event": "adl_delta_halt",
                        "ms": eval_now_ms,
                        "error": err.to_string(),
                    })
                );
                return Err(halt_canary_on_budget(
                    "adl_delta_halt",
                    &handles,
                    &cfg,
                    &journal,
                    telemetry.as_ref(),
                    Some(&v.arc),
                    session_eq,
                    session_start_equity,
                    &daily_loss,
                    &engine,
                    lease_ok,
                    Some(&mut dms_supervisor),
                )
                .await);
            }
            Ok(AdlDeltaAction::HaltAndFlatten {
                net_delta_base,
                elapsed_ms,
                reason,
            }) => {
                eprintln!(
                    "{}",
                    json!({
                        "mode": "canary_error",
                        "event": "adl_delta_halt",
                        "ms": eval_now_ms,
                        "net_delta_base": net_delta_base,
                        "elapsed_ms": elapsed_ms,
                        "reason": reason,
                    })
                );
                return Err(halt_canary_on_budget(
                    "adl_delta_halt",
                    &handles,
                    &cfg,
                    &journal,
                    telemetry.as_ref(),
                    Some(&v.arc),
                    session_eq,
                    session_start_equity,
                    &daily_loss,
                    &engine,
                    lease_ok,
                    Some(&mut dms_supervisor),
                )
                .await);
            }
            Ok(
                ref adl @ AdlDeltaAction::EmergencyReduceLeg {
                    leg,
                    is_buy,
                    qty_base,
                    reduce_only,
                    elapsed_ms,
                    within_response_sla,
                },
            ) => {
                if adl_delta_blocks_action(&action, adl) {
                    eprintln!(
                        "{}",
                        json!({
                            "mode": "canary_warn",
                            "event": "entry_adl_delta_blocked",
                            "ms": eval_now_ms,
                            "leg": format!("{leg:?}"),
                            "is_buy": is_buy,
                            "qty_base": qty_base,
                            "reduce_only": reduce_only,
                            "elapsed_ms": elapsed_ms,
                            "within_response_sla": within_response_sla,
                        })
                    );
                    engine.reconcile_positions(
                        v.account.inv_arc,
                        v.account.inv_xyz,
                        v.arc.receipt_ms,
                        v.hl_rx,
                        eval_now_ms,
                    );
                    true
                } else {
                    eprintln!(
                        "{}",
                        json!({
                            "mode": "canary_warn",
                            "event": "adl_delta_emergency_hedge",
                            "ms": eval_now_ms,
                            "leg": format!("{leg:?}"),
                            "is_buy": is_buy,
                            "qty_base": qty_base,
                            "reduce_only": reduce_only,
                            "elapsed_ms": elapsed_ms,
                            "within_response_sla": within_response_sla,
                        })
                    );
                    false
                }
            }
            Ok(AdlDeltaAction::Balanced { .. }) => false,
        };

        let skip_for_oracle_div = if skip_for_tail_risk || skip_for_adl_delta {
            true
        } else {
            match evaluate_action_oracle_gate(
                &action,
                v.mid(),
                v.account.hl_oracle_px,
                cfg.max_oracle_divergence_bps,
                OracleFreshness {
                    source_ms: v.account.hl_account_time_ms,
                    now_ms: eval_now_ms,
                    max_age_ms: cfg.max_oracle_age_ms,
                    max_future_skew_ms: cfg.tail_risk.max_future_skew_ms,
                },
            ) {
                OracleGateOutcome::InvalidOracle { error } => {
                    eprintln!(
                        "{}",
                        json!({
                            "mode": "canary_error",
                            "event": "oracle_divergence_invalid",
                            "ms": eval_now_ms,
                            "error": error,
                        })
                    );
                    return Err(halt_canary_on_budget(
                        "oracle_divergence_invalid",
                        &handles,
                        &cfg,
                        &journal,
                        telemetry.as_ref(),
                        Some(&v.arc),
                        session_eq,
                        session_start_equity,
                        &daily_loss,
                        &engine,
                        lease_ok,
                        Some(&mut dms_supervisor),
                    )
                    .await);
                }
                OracleGateOutcome::BlockEntryStaleOracle { age_ms } => {
                    eprintln!(
                        "{}",
                        json!({
                            "mode": "canary_warn",
                            "event": "entry_oracle_stale_blocked",
                            "ms": eval_now_ms,
                            "oracle_age_ms": age_ms,
                            "max_oracle_age_ms": cfg.max_oracle_age_ms,
                        })
                    );
                    engine.reconcile_positions(
                        v.account.inv_arc,
                        v.account.inv_xyz,
                        v.arc.receipt_ms,
                        v.hl_rx,
                        eval_now_ms,
                    );
                    true
                }
                OracleGateOutcome::BlockEntryMissingOracle => {
                    eprintln!(
                        "{}",
                        json!({
                            "mode": "canary_warn",
                            "event": "entry_oracle_missing_blocked",
                            "ms": eval_now_ms,
                            "hl_coin": cfg.hl_coin,
                        })
                    );
                    engine.reconcile_positions(
                        v.account.inv_arc,
                        v.account.inv_xyz,
                        v.arc.receipt_ms,
                        v.hl_rx,
                        eval_now_ms,
                    );
                    true
                }
                OracleGateOutcome::BlockEntryDiverged { divergence_bps } => {
                    eprintln!(
                        "{}",
                        json!({
                            "mode": "canary_warn",
                            "event": "entry_oracle_divergence_blocked",
                            "ms": eval_now_ms,
                            "divergence_bps": divergence_bps,
                            "max_oracle_divergence_bps": cfg.max_oracle_divergence_bps,
                        })
                    );
                    engine.reconcile_positions(
                        v.account.inv_arc,
                        v.account.inv_xyz,
                        v.arc.receipt_ms,
                        v.hl_rx,
                        eval_now_ms,
                    );
                    true
                }
                OracleGateOutcome::Allow => false,
            }
        };

        let skip_for_hl_runtime_policy =
            match evaluate_runtime_hl_market_policy(v.account.hl_market.as_ref(), &cfg) {
                RuntimeHlMarketStatus::HaltAndFlatten { reason } => {
                    eprintln!(
                        "{}",
                        json!({
                            "mode": "canary_error",
                            "event": "runtime_hl_market_halt",
                            "ms": eval_now_ms,
                            "reason": reason,
                        })
                    );
                    return Err(halt_canary_on_budget(
                        "hl_market_delisted",
                        &handles,
                        &cfg,
                        &journal,
                        telemetry.as_ref(),
                        Some(&v.arc),
                        session_eq,
                        session_start_equity,
                        &daily_loss,
                        &engine,
                        lease_ok,
                        Some(&mut dms_supervisor),
                    )
                    .await);
                }
                RuntimeHlMarketStatus::ReduceOnly { reason }
                    if matches!(action, BasisAction::EnterPairIoc { .. }) =>
                {
                    eprintln!(
                        "{}",
                        json!({
                            "mode": "canary_warn",
                            "event": "runtime_hl_fee_or_growth_mode_blocked",
                            "ms": eval_now_ms,
                            "reason": reason,
                        })
                    );
                    engine.reconcile_positions(
                        v.account.inv_arc,
                        v.account.inv_xyz,
                        v.arc.receipt_ms,
                        v.hl_rx,
                        eval_now_ms,
                    );
                    true
                }
                RuntimeHlMarketStatus::ReduceOnly { .. } | RuntimeHlMarketStatus::Normal => false,
            };

        let mut skip_for_budget = if skip_for_tail_risk
            || skip_for_adl_delta
            || skip_for_oracle_div
            || skip_for_hl_runtime_policy
        {
            true
        } else if let Some(intent_class) = classify_intent(&action) {
            let pairs = linked_pairs_for_action(&action);
            match admit_multi_bucket_intent(&mut order_budget, eval_now_ms, intent_class, &pairs) {
                DualBudgetOutcome::Allow => false,
                DualBudgetOutcome::SkipEntry { venue, decision } => {
                    eprintln!(
                        "{}",
                        json!({
                            "mode": "canary_warn",
                            "event": "entry_budget_blocked",
                            "ms": eval_now_ms,
                            "venue": venue,
                            "decision": decision,
                        })
                    );
                    engine.reconcile_positions(
                        v.account.inv_arc,
                        v.account.inv_xyz,
                        v.arc.receipt_ms,
                        v.hl_rx,
                        eval_now_ms,
                    );
                    true
                }
                DualBudgetOutcome::HaltRequired { venue } => {
                    let reason = if venue == "arcus" {
                        "arcus_rate_limited"
                    } else {
                        "hl_rate_limited"
                    };
                    eprintln!(
                        "{}",
                        json!({
                            "mode": "canary_error",
                            "event": "order_budget_halted",
                            "ms": eval_now_ms,
                            "reason": reason,
                        })
                    );
                    return Err(halt_canary_on_budget(
                        reason,
                        &handles,
                        &cfg,
                        &journal,
                        telemetry.as_ref(),
                        Some(&v.arc),
                        session_eq,
                        session_start_equity,
                        &daily_loss,
                        &engine,
                        lease_ok,
                        Some(&mut dms_supervisor),
                    )
                    .await);
                }
            }
        } else {
            false
        };

        if !skip_for_budget {
            let verdict = evaluate_pretrade_risk_for_action(
                &mut risk_pipeline,
                &action,
                engine.inv_arc(),
                engine.inv_xyz(),
                process_started.elapsed(),
                daily_loss.risk_scale() <= 0.0,
                lease_ok,
                true,
                false,
            );
            if let RiskVerdict::Blocked(reason) = verdict {
                eprintln!(
                    "{}",
                    json!({
                        "mode": "canary_warn",
                        "event": "pretrade_risk_blocked",
                        "ms": eval_now_ms,
                        "reason": reason,
                    })
                );
                engine.reconcile_positions(
                    v.account.inv_arc,
                    v.account.inv_xyz,
                    v.arc.receipt_ms,
                    v.hl_rx,
                    eval_now_ms,
                );
                skip_for_budget = true;
            }
        }

        if !skip_for_budget && !matches!(action, BasisAction::Hold { .. }) && !account_fresh {
            match reconcile_both_venues(&handles, &cfg).await {
                Ok(fresh_account) => {
                    v.account = fresh_account;
                    cached_account = Some((v.account.clone(), Instant::now()));
                }
                Err(err) => {
                    cached_account = None;
                    let now_ms = unix_ms()?;
                    engine.reconcile_positions(
                        v.account.inv_arc,
                        v.account.inv_xyz,
                        v.arc.receipt_ms,
                        v.hl_rx,
                        now_ms,
                    );
                    let err_msg = format!("{err:#}");
                    if looks_like_rate_limit_error(&err_msg)
                        && let Some(venue) = venue_from_error(&err)
                        && record_multi_bucket_rate_limit(
                            venue,
                            "pre_dispatch_reconcile",
                            now_ms,
                            &mut order_budget,
                        )
                    {
                        return Err(halt_canary_on_budget(
                            venue.label(),
                            &handles,
                            &cfg,
                            &journal,
                            telemetry.as_ref(),
                            Some(&v.arc),
                            session_eq,
                            session_start_equity,
                            &daily_loss,
                            &engine,
                            lease_ok,
                            Some(&mut dms_supervisor),
                        )
                        .await);
                    }
                    record_poll_error(
                        &mut consecutive_poll_errors,
                        &err,
                        now_ms,
                        &handles,
                        &cfg,
                        &journal,
                        telemetry.as_ref(),
                        Some(&mut halt_gate),
                    )
                    .await?;
                    tokio::select! {
                        biased;
                        sig = &mut shutdown => {
                            handle_canary_shutdown(
                                sig,
                                &handles,
                                &cfg,
                                &journal,
                                telemetry.as_ref(),
                                Some(&mut dms_supervisor),
                            )
                            .await?;
                            break;
                        }
                        _ = tokio::time::sleep(Duration::from_millis(cfg.poll_interval_ms)) => continue,
                    }
                }
            }
            verify_and_mark_valuation(
                &handles,
                &cfg,
                &journal,
                telemetry.as_ref(),
                &engine,
                &basis,
                &mut daily_loss,
                &v,
                &mut session_eq,
                session_start_equity,
                lease_ok,
                Some(&mut halt_gate),
            )
            .await?;
            let (arc_eq_cur, hl_eq_cur) = v.account.leg_equities_usd();
            dynamic_max_notional_usd =
                update_dynamic_equity_cap(&mut engine, &cfg, arc_eq_cur, hl_eq_cur);
            let mtm_breached = engine.update_mtm_equity(session_eq);
            persist_mtm_stop(&engine, &mut mtm_store)?;
            if mtm_breached {
                let _ = halt_gate.record_sticky_breach(
                    eval_now_ms as i64,
                    format!("mtm_equity_stop_loss: session_eq={session_eq:.4}"),
                );
            }
            let fresh_now_ms = unix_ms()?;
            match evaluate_runtime_hl_market_policy(v.account.hl_market.as_ref(), &cfg) {
                RuntimeHlMarketStatus::HaltAndFlatten { reason } => {
                    eprintln!(
                        "{}",
                        json!({
                            "mode": "canary_error",
                            "event": "pre_dispatch_runtime_hl_market_halt",
                            "ms": fresh_now_ms,
                            "reason": reason,
                        })
                    );
                    return Err(halt_canary_on_budget(
                        "hl_market_delisted",
                        &handles,
                        &cfg,
                        &journal,
                        telemetry.as_ref(),
                        Some(&v.arc),
                        session_eq,
                        session_start_equity,
                        &daily_loss,
                        &engine,
                        lease_ok,
                        Some(&mut dms_supervisor),
                    )
                    .await);
                }
                RuntimeHlMarketStatus::ReduceOnly { reason }
                    if matches!(action, BasisAction::EnterPairIoc { .. }) =>
                {
                    eprintln!(
                        "{}",
                        json!({
                            "mode": "canary_warn",
                            "event": "pre_dispatch_runtime_hl_fee_or_growth_mode_blocked",
                            "ms": fresh_now_ms,
                            "reason": reason,
                        })
                    );
                    engine.reconcile_positions(
                        v.account.inv_arc,
                        v.account.inv_xyz,
                        v.arc.receipt_ms,
                        v.hl_rx,
                        fresh_now_ms,
                    );
                    continue;
                }
                RuntimeHlMarketStatus::ReduceOnly { .. } | RuntimeHlMarketStatus::Normal => {}
            }
            match evaluate_hl_basis_tail_risk(
                fresh_now_ms,
                v.account.hl_equity.to_f64().unwrap_or(f64::NAN),
                v.account.hl_margin_used.to_f64().unwrap_or(f64::NAN),
                liquidation_distance_bps(v.account.inv_xyz, v.mid(), v.account.hl_liq_px),
                &cfg.tail_risk,
            ) {
                Err(err) => {
                    eprintln!(
                        "{}",
                        json!({
                            "mode": "canary_error",
                            "event": "pre_dispatch_tail_risk_halt",
                            "ms": fresh_now_ms,
                            "error": err.to_string(),
                        })
                    );
                    return Err(halt_canary_on_budget(
                        "tail_risk_halt",
                        &handles,
                        &cfg,
                        &journal,
                        telemetry.as_ref(),
                        Some(&v.arc),
                        session_eq,
                        session_start_equity,
                        &daily_loss,
                        &engine,
                        lease_ok,
                        Some(&mut dms_supervisor),
                    )
                    .await);
                }
                Ok(assess) if assess.action == TailRiskAction::HaltAndFlatten => {
                    eprintln!(
                        "{}",
                        json!({
                            "mode": "canary_error",
                            "event": "pre_dispatch_tail_risk_halt",
                            "ms": fresh_now_ms,
                            "reasons": assess.reasons,
                            "max_margin_util": assess.max_margin_util,
                            "min_liq_buffer_bps": assess.min_liq_buffer_bps,
                        })
                    );
                    return Err(halt_canary_on_budget(
                        "tail_risk_halt",
                        &handles,
                        &cfg,
                        &journal,
                        telemetry.as_ref(),
                        Some(&v.arc),
                        session_eq,
                        session_start_equity,
                        &daily_loss,
                        &engine,
                        lease_ok,
                        Some(&mut dms_supervisor),
                    )
                    .await);
                }
                Ok(assess)
                    if assess.action == TailRiskAction::ReduceOnly
                        && matches!(action, BasisAction::EnterPairIoc { .. }) =>
                {
                    eprintln!(
                        "{}",
                        json!({
                            "mode": "canary_warn",
                            "event": "pre_dispatch_entry_tail_risk_blocked",
                            "ms": fresh_now_ms,
                            "reasons": assess.reasons,
                            "max_margin_util": assess.max_margin_util,
                            "min_liq_buffer_bps": assess.min_liq_buffer_bps,
                        })
                    );
                    engine.reconcile_positions(
                        v.account.inv_arc,
                        v.account.inv_xyz,
                        v.arc.receipt_ms,
                        v.hl_rx,
                        fresh_now_ms,
                    );
                    continue;
                }
                Ok(_) => {}
            }
            match evaluate_action_oracle_gate(
                &action,
                v.mid(),
                v.account.hl_oracle_px,
                cfg.max_oracle_divergence_bps,
                OracleFreshness {
                    source_ms: v.account.hl_account_time_ms,
                    now_ms: fresh_now_ms,
                    max_age_ms: cfg.max_oracle_age_ms,
                    max_future_skew_ms: cfg.tail_risk.max_future_skew_ms,
                },
            ) {
                OracleGateOutcome::InvalidOracle { error } => {
                    eprintln!(
                        "{}",
                        json!({
                            "mode": "canary_error",
                            "event": "oracle_divergence_invalid",
                            "ms": fresh_now_ms,
                            "error": error,
                        })
                    );
                    return Err(halt_canary_on_budget(
                        "oracle_divergence_invalid",
                        &handles,
                        &cfg,
                        &journal,
                        telemetry.as_ref(),
                        Some(&v.arc),
                        session_eq,
                        session_start_equity,
                        &daily_loss,
                        &engine,
                        lease_ok,
                        Some(&mut dms_supervisor),
                    )
                    .await);
                }
                OracleGateOutcome::BlockEntryStaleOracle { age_ms } => {
                    eprintln!(
                        "{}",
                        json!({
                            "mode": "canary_warn",
                            "event": "pre_dispatch_entry_oracle_stale_blocked",
                            "ms": fresh_now_ms,
                            "oracle_age_ms": age_ms,
                            "max_oracle_age_ms": cfg.max_oracle_age_ms,
                        })
                    );
                    engine.reconcile_positions(
                        v.account.inv_arc,
                        v.account.inv_xyz,
                        v.arc.receipt_ms,
                        v.hl_rx,
                        fresh_now_ms,
                    );
                    continue;
                }
                OracleGateOutcome::BlockEntryMissingOracle => {
                    eprintln!(
                        "{}",
                        json!({
                            "mode": "canary_warn",
                            "event": "pre_dispatch_entry_oracle_missing_blocked",
                            "ms": fresh_now_ms,
                            "hl_coin": cfg.hl_coin,
                        })
                    );
                    engine.reconcile_positions(
                        v.account.inv_arc,
                        v.account.inv_xyz,
                        v.arc.receipt_ms,
                        v.hl_rx,
                        fresh_now_ms,
                    );
                    continue;
                }
                OracleGateOutcome::BlockEntryDiverged { divergence_bps } => {
                    eprintln!(
                        "{}",
                        json!({
                            "mode": "canary_warn",
                            "event": "pre_dispatch_entry_oracle_divergence_blocked",
                            "ms": fresh_now_ms,
                            "divergence_bps": divergence_bps,
                            "max_oracle_divergence_bps": cfg.max_oracle_divergence_bps,
                        })
                    );
                    engine.reconcile_positions(
                        v.account.inv_arc,
                        v.account.inv_xyz,
                        v.arc.receipt_ms,
                        v.hl_rx,
                        fresh_now_ms,
                    );
                    continue;
                }
                OracleGateOutcome::Allow => {}
            }
            let brake_tightened = matches!(
                action,
                BasisAction::EnterPairIoc { brake_scale, .. }
                    if daily_loss.risk_scale() < brake_scale
            );
            if v.fresh(&cfg, fresh_now_ms).is_err() || brake_tightened {
                engine.reconcile_positions(
                    v.account.inv_arc,
                    v.account.inv_xyz,
                    v.arc.receipt_ms,
                    v.hl_rx,
                    fresh_now_ms,
                );
                continue;
            }
        }
        let arc_snap = &v.arc;
        let hl_book = &v.hl;

        if !skip_for_budget {
            match action {
                BasisAction::Hold { .. } => {}
                BasisAction::HaltAndFlatten { reason, .. } => {
                    let halt_reason: &'static str = if reason == "corporate_action_force_flat" {
                        "corporate_action_force_flat"
                    } else {
                        "engine_halt_and_flatten"
                    };
                    let _ = halt_gate.record_sticky_breach(
                        eval_now_ms as i64,
                        format!("{halt_reason}: {reason}"),
                    );
                    eprintln!(
                        "{}",
                        json!({
                            "mode": "canary_error",
                            "event": halt_reason,
                            "ms": eval_now_ms,
                            "reason": reason,
                        })
                    );
                    return Err(halt_canary_on_budget(
                        halt_reason,
                        &handles,
                        &cfg,
                        &journal,
                        telemetry.as_ref(),
                        Some(arc_snap),
                        session_eq,
                        session_start_equity,
                        &daily_loss,
                        &engine,
                        lease_ok,
                        Some(&mut dms_supervisor),
                    )
                    .await);
                }
                BasisAction::EmergencyReduceArcus {
                    is_buy,
                    qty,
                    limit_price,
                    reduce_only,
                } => {
                    let arc_cid = journal
                        .next_arcus_client_order_id()
                        .map(|id| id.to_string())
                        .unwrap_or_else(|_| format!("axr{}", uuid::Uuid::new_v4().simple()));
                    let intent_id = format!("res-arc-{eval_now_ms}");
                    let arc_px =
                        quantize_arcus_limit_price(limit_price, &handles.arc_market, is_buy)?;
                    let arc_side = if is_buy {
                        ArcusSide::Buy
                    } else {
                        ArcusSide::Sell
                    };
                    let arc_order = LimitOrder {
                        side: arc_side,
                        quantity: qty,
                        price: arc_px,
                        time_in_force: ArcusTif::Ioc,
                        reduce_only,
                        client_id: &arc_cid,
                    };
                    let arc_prepared = handles
                        .arc_trading
                        .prepare_limit(&handles.arc_market, arc_order)?;
                    let sent_at_ms = unix_ms()?;
                    let arc_intent = ArcusLegIntent {
                        market_id: handles.arc_market.market_id,
                        client_id: arc_cid.clone(),
                        side: arc_side,
                        qty,
                        limit_price: arc_px,
                        sent_at_us: sent_at_ms.saturating_mul(1_000),
                        prev_inv_arc: engine.inv_arc(),
                    };
                    journal.append(&BasisJournalEvent::IntentOpen {
                        intent_id: intent_id.clone(),
                        kind: "residual_arcus_reduce".into(),
                        arcus_client_id: Some(arc_cid.clone()),
                        hl_cloid: None,
                        qty,
                        journal_ms: sent_at_ms,
                    })?;
                    let sig = shutdown
                        .as_mut()
                        .now_or_never()
                        .or_else(|| stop.requested().then_some("stop_requested"));
                    if !v.admit_journaled(
                        &cfg,
                        (cfg.require_arcus_cancel_lease && !reduce_only).then_some(&dms_supervisor),
                        sig.is_some(),
                        &journal,
                        &intent_id,
                        &mut engine,
                    )? {
                        if let Some(sig) = sig {
                            drop(arc_prepared);
                            handle_canary_shutdown(
                                sig,
                                &handles,
                                &cfg,
                                &journal,
                                telemetry.as_ref(),
                                Some(&mut dms_supervisor),
                            )
                            .await?;
                            break;
                        }
                        continue;
                    }
                    order_budget.record_linked_dispatch(
                        sent_at_ms,
                        &[LinkedLimitWeightPair::unit("arcus")],
                    );
                    let exec_started = Instant::now();
                    let arc_res = handles.arc_trading.submit_limit(arc_prepared).await;
                    let exec_ms = exec_started.elapsed().as_secs_f64() * 1_000.0;
                    let arc_submit = classify_arcus_submit(&arc_res, &arc_cid);
                    let arc_rate_limited = is_arcus_rate_limit(&arc_res, &arc_submit);
                    let rl_ms = if arc_rate_limited {
                        unix_ms()?
                    } else {
                        sent_at_ms
                    };
                    let arc_halted = update_multi_bucket_submit_budget(
                        BudgetVenue::Arcus,
                        "residual_arcus_reduce",
                        rl_ms,
                        arc_res.is_ok(),
                        arc_rate_limited,
                        &mut arcus_order_rate_limited,
                        &mut order_budget,
                    );
                    let _ = finalize_reconciled_intent(
                        &handles,
                        &cfg,
                        &journal,
                        telemetry.as_ref(),
                        &mut engine,
                        &mut basis,
                        session_start_equity,
                        &mut daily_loss,
                        &mut session_eq,
                        lease_ok,
                        "residual_arcus_reduce",
                        intent_id,
                        Some((&arc_intent, &arc_submit)),
                        None,
                        exec_ms,
                        Some(&mut halt_gate),
                    )
                    .await?;
                    cached_account = None;
                    last_snapshot_at = Instant::now();
                    if arc_halted {
                        return Err(halt_canary_on_budget(
                            "arcus_rate_limited",
                            &handles,
                            &cfg,
                            &journal,
                            telemetry.as_ref(),
                            Some(arc_snap),
                            session_eq,
                            session_start_equity,
                            &daily_loss,
                            &engine,
                            lease_ok,
                            Some(&mut dms_supervisor),
                        )
                        .await);
                    }
                }
                BasisAction::HedgeResidualXyz {
                    is_buy,
                    qty,
                    limit_price,
                    reduce_only,
                } => {
                    let q = quantize_hl_base_qty(qty, handles.hl_market.asset.sz_decimals)?;
                    let min_ntl = engine.constraints().hl_min_order_notional_usd;
                    let cons_ntl = (q * limit_price).to_f64().unwrap_or(0.0);
                    if q <= Decimal::ZERO
                        || (!reduce_only && cons_ntl < min_ntl.min(HL_MIN_ORDER_NOTIONAL_USD))
                    {
                        emit_basis_snapshot(
                            telemetry.as_ref(),
                            &cfg,
                            session_eq,
                            session_start_equity,
                            &daily_loss,
                            &engine,
                            arc_snap,
                            lease_ok,
                            true,
                        );
                        let _ = handle_canary_shutdown(
                            "residual_below_hl_min",
                            &handles,
                            &cfg,
                            &journal,
                            telemetry.as_ref(),
                            Some(&mut dms_supervisor),
                        )
                        .await;
                        bail!(
                            "aborting canary: residual quantized below Hyperliquid minimum lot/notional"
                        );
                    }
                    let cloid = format!("0x{}", uuid::Uuid::new_v4().simple());
                    let intent_id = format!("res-{eval_now_ms}");
                    let order = handles.hl_market.asset.normalize_order(PerpOrder {
                        is_buy,
                        limit_price,
                        size: q,
                        reduce_only,
                        time_in_force: HlTif::Ioc,
                        client_order_id: Some(cloid.clone()),
                    })?;
                    let wire = OrderWire::new(
                        handles.hl_market.asset_id,
                        &handles.hl_market.asset,
                        &order,
                    )?;
                    let hl_action = OrderAction::new(vec![wire])?;
                    let touch = if is_buy {
                        hl_book.bbo.ask
                    } else {
                        hl_book.bbo.bid
                    };
                    ensure!(
                        q <= cfg.leg_capacity(
                            order.limit_price.max(touch),
                            engine.inv_xyz(),
                            is_buy,
                            reduce_only
                        ),
                        "normalized residual exceeds cap"
                    );
                    let hl_prepared = handles.hl_trading.prepare_orders(&hl_action, None).await?;
                    let sent_at_ms = unix_ms()?;
                    let hl_intent = HlLegIntent {
                        cloid: cloid.clone(),
                        coin: cfg.hl_coin.clone(),
                        is_buy,
                        qty: q,
                        limit_price: order.limit_price,
                        sent_at_ms,
                        prev_inv_xyz: engine.inv_xyz(),
                    };
                    journal.append(&BasisJournalEvent::IntentOpen {
                        intent_id: intent_id.clone(),
                        kind: "residual_hedge".into(),
                        arcus_client_id: None,
                        hl_cloid: Some(cloid),
                        qty: q,
                        journal_ms: sent_at_ms,
                    })?;
                    let sig = shutdown
                        .as_mut()
                        .now_or_never()
                        .or_else(|| stop.requested().then_some("stop_requested"));
                    if !v.admit_journaled(
                        &cfg,
                        (cfg.require_arcus_cancel_lease && !reduce_only).then_some(&dms_supervisor),
                        sig.is_some(),
                        &journal,
                        &intent_id,
                        &mut engine,
                    )? {
                        if let Some(sig) = sig {
                            drop(hl_prepared);
                            handle_canary_shutdown(
                                sig,
                                &handles,
                                &cfg,
                                &journal,
                                telemetry.as_ref(),
                                Some(&mut dms_supervisor),
                            )
                            .await?;
                            break;
                        }
                        continue;
                    }
                    order_budget
                        .record_linked_dispatch(sent_at_ms, &[LinkedLimitWeightPair::unit("hl")]);
                    let exec_started = Instant::now();
                    let hl_submit_res = hl_prepared.send().await;
                    let exec_ms = exec_started.elapsed().as_secs_f64() * 1_000.0;
                    let hl_submit = classify_hl_submit(&hl_submit_res, q);
                    let hl_rate_limited = is_hl_rate_limit(&hl_submit_res, &hl_submit);
                    let rl_ms = if hl_rate_limited {
                        unix_ms()?
                    } else {
                        sent_at_ms
                    };
                    let hl_halted = update_multi_bucket_submit_budget(
                        BudgetVenue::Hl,
                        "residual_hedge",
                        rl_ms,
                        hl_submit_res.is_ok(),
                        hl_rate_limited,
                        &mut hl_order_rate_limited,
                        &mut order_budget,
                    );
                    if !matches!(
                        hl_submit,
                        HlSubmitOutcome::FilledAck { .. } | HlSubmitOutcome::CanceledAck
                    ) {
                        eprintln!(
                            "{}",
                            json!({
                                "mode": "canary_warn",
                                "event": "residual_submit_non_ok",
                                "intent_id": intent_id,
                                "hl_outcome": if hl_rate_limited {
                                    "hl_rate_limited".to_owned()
                                } else {
                                    format!("{hl_submit:?}")
                                },
                            })
                        );
                    }
                    let finalized = finalize_reconciled_intent(
                        &handles,
                        &cfg,
                        &journal,
                        telemetry.as_ref(),
                        &mut engine,
                        &mut basis,
                        session_start_equity,
                        &mut daily_loss,
                        &mut session_eq,
                        lease_ok,
                        "residual_hedge",
                        intent_id,
                        None,
                        Some((&hl_intent, &hl_submit)),
                        exec_ms,
                        Some(&mut halt_gate),
                    )
                    .await?;
                    cached_account = None;
                    if hl_halted {
                        return Err(halt_canary_on_budget(
                            "hl_rate_limited",
                            &handles,
                            &cfg,
                            &journal,
                            telemetry.as_ref(),
                            Some(arc_snap),
                            session_eq,
                            session_start_equity,
                            &daily_loss,
                            &engine,
                            lease_ok,
                            Some(&mut dms_supervisor),
                        )
                        .await);
                    }
                    if finalized.hl_rejected
                        && (engine.inv_arc() + engine.inv_xyz()).abs() > Decimal::new(1, 6)
                    {
                        consecutive_residual_rejects =
                            consecutive_residual_rejects.saturating_add(1);
                        if consecutive_residual_rejects >= MAX_CONSECUTIVE_RESIDUAL_REJECTS {
                            emit_basis_snapshot(
                                telemetry.as_ref(),
                                &cfg,
                                session_eq,
                                session_start_equity,
                                &daily_loss,
                                &engine,
                                arc_snap,
                                lease_ok,
                                true,
                            );
                            let _ = handle_canary_shutdown(
                                "residual_hedge_rejected",
                                &handles,
                                &cfg,
                                &journal,
                                telemetry.as_ref(),
                                Some(&mut dms_supervisor),
                            )
                            .await;
                            bail!(
                                "aborting canary after {consecutive_residual_rejects} consecutive HL residual hedge rejections"
                            );
                        }
                    } else {
                        consecutive_residual_rejects = 0;
                    }
                    last_snapshot_at = Instant::now();
                }
                BasisAction::EnterPairIoc {
                    direction_arcus_buy,
                    qty,
                    arcus_limit_px,
                    xyz_limit_px,
                    ..
                }
                | BasisAction::ExitPairIoc {
                    direction_arcus_buy,
                    qty,
                    arcus_limit_px,
                    xyz_limit_px,
                    ..
                } => {
                    consecutive_residual_rejects = 0;
                    let reduce_only = matches!(action, BasisAction::ExitPairIoc { .. });
                    let q = quantize_shared_base_qty(
                        qty,
                        handles.arc_market.step_size,
                        handles.hl_market.asset.sz_decimals,
                    )?;
                    if q > Decimal::ZERO {
                        let arc_cid = journal
                            .next_arcus_client_order_id()
                            .map(|id| id.to_string())
                            .unwrap_or_else(|_| format!("axb{}", uuid::Uuid::new_v4().simple()));
                        let hl_cloid = format!("0x{}", uuid::Uuid::new_v4().simple());
                        let intent_id = format!("pair-{eval_now_ms}");
                        let kind = if reduce_only {
                            "exit_pair"
                        } else {
                            "entry_pair"
                        };
                        let arc_px = quantize_arcus_limit_price(
                            arcus_limit_px,
                            &handles.arc_market,
                            direction_arcus_buy,
                        )?;
                        let arc_side = if direction_arcus_buy {
                            ArcusSide::Buy
                        } else {
                            ArcusSide::Sell
                        };
                        let arc_touch = if direction_arcus_buy {
                            arc_snap.ask_px
                        } else {
                            arc_snap.bid_px
                        };
                        let hl_touch = if direction_arcus_buy {
                            hl_book.bbo.bid
                        } else {
                            hl_book.bbo.ask
                        };
                        let leg_plan = engine.select_leg_plan(direction_arcus_buy);
                        let (arcus_fee_rate, hl_fee_rate) = (
                            cfg.arcus_fee_rate(reduce_only),
                            cfg.hl_fee_rate(reduce_only),
                        );

                        match cfg.execution_mode {
                            BasisExecutionMode::Concurrent => {
                                let arc_order = LimitOrder {
                                    side: arc_side,
                                    quantity: q,
                                    price: arc_px,
                                    time_in_force: ArcusTif::Ioc,
                                    reduce_only,
                                    client_id: &arc_cid,
                                };
                                let hl_order =
                                    handles.hl_market.asset.normalize_order(PerpOrder {
                                        is_buy: !direction_arcus_buy,
                                        limit_price: xyz_limit_px,
                                        size: q,
                                        reduce_only,
                                        time_in_force: HlTif::Ioc,
                                        client_order_id: Some(hl_cloid.clone()),
                                    })?;
                                let hl_wire = OrderWire::new(
                                    handles.hl_market.asset_id,
                                    &handles.hl_market.asset,
                                    &hl_order,
                                )?;
                                let hl_action = OrderAction::new(vec![hl_wire])?;
                                ensure!(
                                    q <= cfg.leg_capacity(
                                        arc_px.max(arc_touch),
                                        engine.inv_arc(),
                                        direction_arcus_buy,
                                        reduce_only
                                    ) && q
                                        <= cfg.leg_capacity(
                                            hl_order.limit_price.max(hl_touch),
                                            engine.inv_xyz(),
                                            !direction_arcus_buy,
                                            reduce_only
                                        ),
                                    "normalized pair exceeds order or position cap"
                                );
                                if !reduce_only {
                                    let ref_px = arc_px
                                        .max(arc_touch)
                                        .max(hl_order.limit_price.max(hl_touch))
                                        .to_f64()
                                        .unwrap_or(0.0);
                                    let projected_open_usd =
                                        (engine.inv_arc().abs().max(engine.inv_xyz().abs()) + q)
                                            .to_f64()
                                            .unwrap_or(f64::INFINITY)
                                            * ref_px;
                                    ensure!(
                                        dynamic_max_notional_usd > 0.0
                                            && projected_open_usd
                                                <= dynamic_max_notional_usd + 1e-6,
                                        "normalized entry exceeds dynamic equity cap ({projected_open_usd:.2} > {dynamic_max_notional_usd:.2})"
                                    );
                                }
                                let (arc_prepared, hl_prepared) = prepare_pair(
                                    &handles.arc_trading,
                                    &handles.arc_market,
                                    arc_order,
                                    handles.hl_trading.prepare_orders(&hl_action, None),
                                )
                                .await?;
                                let sent_at_ms = unix_ms()?;
                                let arc_intent = ArcusLegIntent {
                                    market_id: handles.arc_market.market_id,
                                    client_id: arc_cid.clone(),
                                    side: arc_side,
                                    qty: q,
                                    limit_price: arc_px,
                                    sent_at_us: sent_at_ms.saturating_mul(1_000),
                                    prev_inv_arc: engine.inv_arc(),
                                };
                                let hl_intent = HlLegIntent {
                                    cloid: hl_cloid.clone(),
                                    coin: cfg.hl_coin.clone(),
                                    is_buy: !direction_arcus_buy,
                                    qty: q,
                                    limit_price: hl_order.limit_price,
                                    sent_at_ms,
                                    prev_inv_xyz: engine.inv_xyz(),
                                };
                                journal.append(&BasisJournalEvent::IntentOpen {
                                    intent_id: intent_id.clone(),
                                    kind: kind.into(),
                                    arcus_client_id: Some(arc_cid.clone()),
                                    hl_cloid: Some(hl_cloid),
                                    qty: q,
                                    journal_ms: sent_at_ms,
                                })?;
                                let sig = shutdown
                                    .as_mut()
                                    .now_or_never()
                                    .or_else(|| stop.requested().then_some("stop_requested"));
                                if !v.admit_journaled(
                                    &cfg,
                                    (cfg.require_arcus_cancel_lease && !reduce_only)
                                        .then_some(&dms_supervisor),
                                    sig.is_some(),
                                    &journal,
                                    &intent_id,
                                    &mut engine,
                                )? {
                                    if let Some(sig) = sig {
                                        drop((arc_prepared, hl_prepared));
                                        handle_canary_shutdown(
                                            sig,
                                            &handles,
                                            &cfg,
                                            &journal,
                                            telemetry.as_ref(),
                                            Some(&mut dms_supervisor),
                                        )
                                        .await?;
                                        break;
                                    }
                                    continue;
                                }
                                order_budget.record_linked_dispatch(
                                    sent_at_ms,
                                    &[
                                        LinkedLimitWeightPair::unit("arcus"),
                                        LinkedLimitWeightPair::unit("hl"),
                                    ],
                                );
                                let exec_started = Instant::now();
                                let (arc_res, hl_res) = tokio::join!(
                                    handles.arc_trading.submit_limit(arc_prepared),
                                    hl_prepared.send()
                                );
                                let exec_ms = exec_started.elapsed().as_secs_f64() * 1_000.0;
                                let arc_submit = classify_arcus_submit(&arc_res, &arc_cid);
                                let hl_submit = classify_hl_submit(&hl_res, q);
                                let arc_rate_limited = is_arcus_rate_limit(&arc_res, &arc_submit);
                                let hl_rate_limited = is_hl_rate_limit(&hl_res, &hl_submit);
                                let post_ms = if arc_rate_limited || hl_rate_limited {
                                    unix_ms()?
                                } else {
                                    sent_at_ms
                                };
                                let arc_halted = update_multi_bucket_submit_budget(
                                    BudgetVenue::Arcus,
                                    kind,
                                    post_ms,
                                    arc_res.is_ok(),
                                    arc_rate_limited,
                                    &mut arcus_order_rate_limited,
                                    &mut order_budget,
                                );
                                let hl_halted = update_multi_bucket_submit_budget(
                                    BudgetVenue::Hl,
                                    kind,
                                    post_ms,
                                    hl_res.is_ok(),
                                    hl_rate_limited,
                                    &mut hl_order_rate_limited,
                                    &mut order_budget,
                                );
                                if matches!(
                                    arc_submit,
                                    ArcusSubmitOutcome::GatewayRejected { .. }
                                        | ArcusSubmitOutcome::HardRejected { .. }
                                        | ArcusSubmitOutcome::Ambiguous { .. }
                                ) || !matches!(
                                    hl_submit,
                                    HlSubmitOutcome::FilledAck { .. }
                                        | HlSubmitOutcome::CanceledAck
                                ) {
                                    let single_leg_miss = true;
                                    engine.record_hedge_miss(sent_at_ms as i64);
                                    let hl_filled =
                                        matches!(hl_submit, HlSubmitOutcome::FilledAck { .. });
                                    let arc_ok = matches!(
                                        arc_submit,
                                        ArcusSubmitOutcome::GatewayAccepted { .. }
                                    );
                                    if arc_ok != hl_filled {
                                        let decision = evaluate_oneleg_recovery(
                                            &cfg.oneleg_recovery,
                                            &OneLegRecoveryInput {
                                                first_leg_venue: if arc_ok {
                                                    BasisVenue::Arcus
                                                } else {
                                                    BasisVenue::Hyperliquid
                                                },
                                                first_leg_is_buy: if arc_ok {
                                                    direction_arcus_buy
                                                } else {
                                                    !direction_arcus_buy
                                                },
                                                first_leg_fill_px: if arc_ok {
                                                    arc_px
                                                } else {
                                                    hl_order.limit_price
                                                },
                                                first_leg_current_bid: if arc_ok {
                                                    arc_snap.bid_px
                                                } else {
                                                    hl_book.bbo.bid
                                                },
                                                first_leg_current_ask: if arc_ok {
                                                    arc_snap.ask_px
                                                } else {
                                                    hl_book.bbo.ask
                                                },
                                                hedge_venue_touch_px: if arc_ok {
                                                    hl_touch
                                                } else {
                                                    arc_touch
                                                },
                                                roundtrip_fee_bps: cfg.total_roundtrip_fee_bps(),
                                                elapsed_ms: exec_ms as i64,
                                            },
                                        );
                                        let outcome = match &decision {
                                            OneLegRecoveryDecision::PlaceBoundedHedge {
                                                ..
                                            } => OrphanOutcome::RecoveredWithinBound,
                                            OneLegRecoveryDecision::AbortAndFlattenFirstLeg {
                                                ..
                                            } => OrphanOutcome::AbortedAndFlattened,
                                        };
                                        let shortfall = OrphanImplementationShortfall::compute(
                                            &intent_id,
                                            if arc_ok {
                                                BasisVenue::Arcus
                                            } else {
                                                BasisVenue::Hyperliquid
                                            },
                                            leg_plan.hedge_leg,
                                            direction_arcus_buy,
                                            q,
                                            arc_touch,
                                            arc_px,
                                            hl_touch,
                                            hl_order.limit_price,
                                            cfg.entry_bp,
                                            cfg.total_roundtrip_fee_bps() * 0.5,
                                            outcome,
                                        );
                                        eprintln!(
                                            "{{\"mode\":\"canary_warn\",\"event\":\"orphan_shortfall\",\"avoided_arcus_taker\":{},\"decision\":{:?},\"shortfall\":{}}}",
                                            leg_plan.avoided_arcus_taker_on_hedge,
                                            decision,
                                            shortfall.to_log_json()
                                        );
                                    }
                                    eprintln!(
                                        "{}",
                                        json!({
                                            "mode": "canary_warn",
                                            "event": "pair_submit_non_ok",
                                            "intent_id": intent_id,
                                            "single_leg_miss": single_leg_miss,
                                            "arc_outcome": if arc_rate_limited {
                                                "arcus_rate_limited".to_owned()
                                            } else {
                                                format!("{arc_submit:?}")
                                            },
                                            "hl_outcome": if hl_rate_limited {
                                                "hl_rate_limited".to_owned()
                                            } else {
                                                format!("{hl_submit:?}")
                                            },
                                        })
                                    );
                                }
                                let finalized = finalize_reconciled_intent(
                                    &handles,
                                    &cfg,
                                    &journal,
                                    telemetry.as_ref(),
                                    &mut engine,
                                    &mut basis,
                                    session_start_equity,
                                    &mut daily_loss,
                                    &mut session_eq,
                                    lease_ok,
                                    kind,
                                    intent_id.clone(),
                                    Some((&arc_intent, &arc_submit)),
                                    Some((&hl_intent, &hl_submit)),
                                    exec_ms,
                                    Some(&mut halt_gate),
                                )
                                .await?;
                                let (l1_sig, l2_sig, l1_q, l1_px, l2_q, l2_px, l1_fee, l2_fee) =
                                    match leg_plan.first_leg {
                                        BasisVenue::Arcus => (
                                            arc_touch,
                                            hl_touch,
                                            finalized
                                                .arc_proof
                                                .as_ref()
                                                .map_or(Decimal::ZERO, |p| p.filled_qty),
                                            finalized.arc_proof.as_ref().and_then(|p| p.avg_price),
                                            finalized
                                                .hl_proof
                                                .as_ref()
                                                .map_or(Decimal::ZERO, |p| p.filled_qty),
                                            finalized.hl_proof.as_ref().and_then(|p| p.avg_price),
                                            arcus_fee_rate,
                                            hl_fee_rate,
                                        ),
                                        BasisVenue::Hyperliquid => (
                                            hl_touch,
                                            arc_touch,
                                            finalized
                                                .hl_proof
                                                .as_ref()
                                                .map_or(Decimal::ZERO, |p| p.filled_qty),
                                            finalized.hl_proof.as_ref().and_then(|p| p.avg_price),
                                            finalized
                                                .arc_proof
                                                .as_ref()
                                                .map_or(Decimal::ZERO, |p| p.filled_qty),
                                            finalized.arc_proof.as_ref().and_then(|p| p.avg_price),
                                            hl_fee_rate,
                                            arcus_fee_rate,
                                        ),
                                    };
                                let is_rec = ImplementationShortfallRecord::compute(
                                    &ImplementationShortfallInput {
                                        intent_id: intent_id.clone(),
                                        execution_mode: cfg.execution_mode,
                                        direction_arcus_buy,
                                        leg1_venue: leg_plan.first_leg,
                                        leg2_venue: leg_plan.hedge_leg,
                                        leg1_is_buy: leg_plan.first_leg_is_buy,
                                        target_qty: q,
                                        leg1_signal_px: l1_sig,
                                        leg2_signal_px: l2_sig,
                                        leg1_arrival_px: l1_sig,
                                        leg2_arrival_px: l2_sig,
                                        leg1_filled_qty: l1_q,
                                        leg1_fill_px: l1_px,
                                        leg2_filled_qty: l2_q,
                                        leg2_fill_px: l2_px,
                                        orphan_unwind_qty: Decimal::ZERO,
                                        orphan_unwind_px: None,
                                        leg1_fee_rate: l1_fee,
                                        leg2_fee_rate: l2_fee,
                                        orphan_unwind_fee_rate: l1_fee,
                                        funding_net_usd: 0.0,
                                        signal_ts_ms: eval_now_ms,
                                        arrival_ts_ms: sent_at_ms,
                                        recorded_ms: unix_ms()?,
                                    },
                                );
                                emit_is_record(&is_rec);
                                if l1_q > Decimal::ZERO {
                                    pending_markouts.push_back(PendingMarkoutRecord {
                                        record: is_rec,
                                        leg1_is_buy: leg_plan.first_leg_is_buy,
                                        leg1_fill_px: l1_px,
                                        leg2_fill_px: l2_px,
                                        fill_ms: sent_at_ms,
                                    });
                                }
                                let mtm_breached = engine.update_mtm_equity(session_eq);
                                persist_mtm_stop(&engine, &mut mtm_store)?;
                                if mtm_breached {
                                    let _ = halt_gate.record_sticky_breach(
                                        sent_at_ms as i64,
                                        format!("mtm_equity_stop_loss: session_eq={session_eq:.4}"),
                                    );
                                }
                                cached_account = None;
                                last_snapshot_at = Instant::now();
                                if arc_halted || hl_halted {
                                    let halt_reason = if arc_halted {
                                        "arcus_rate_limited"
                                    } else {
                                        "hl_rate_limited"
                                    };
                                    let _ = halt_gate.record_halt(
                                        sent_at_ms as i64,
                                        PersistentHaltGate::classify_error(halt_reason),
                                    );
                                    return Err(halt_canary_on_budget(
                                        halt_reason,
                                        &handles,
                                        &cfg,
                                        &journal,
                                        telemetry.as_ref(),
                                        Some(arc_snap),
                                        session_eq,
                                        session_start_equity,
                                        &daily_loss,
                                        &engine,
                                        lease_ok,
                                        Some(&mut dms_supervisor),
                                    )
                                    .await);
                                }
                            }
                            BasisExecutionMode::SequentialBounded => {
                                // Sequential thin-leg-first execution: dispatch Leg 1, confirm
                                // fill qty, then dispatch P&L-bounded Leg 2 (or flatten Leg 1).
                                let leg1_is_arcus = leg_plan.first_leg == BasisVenue::Arcus;
                                if leg1_is_arcus {
                                    let arc_order = LimitOrder {
                                        side: arc_side,
                                        quantity: q,
                                        price: arc_px,
                                        time_in_force: ArcusTif::Ioc,
                                        reduce_only,
                                        client_id: &arc_cid,
                                    };
                                    ensure!(
                                        q <= cfg.leg_capacity(
                                            arc_px.max(arc_touch),
                                            engine.inv_arc(),
                                            direction_arcus_buy,
                                            reduce_only
                                        ),
                                        "normalized leg1 exceeds Arcus order/position cap"
                                    );
                                    if !reduce_only {
                                        let ref_px = arc_px
                                            .max(arc_touch)
                                            .max(hl_touch)
                                            .to_f64()
                                            .unwrap_or(0.0);
                                        let projected_open_usd =
                                            (engine.inv_arc().abs().max(engine.inv_xyz().abs())
                                                + q)
                                                .to_f64()
                                                .unwrap_or(f64::INFINITY)
                                                * ref_px;
                                        ensure!(
                                            dynamic_max_notional_usd > 0.0
                                                && projected_open_usd
                                                    <= dynamic_max_notional_usd + 1e-6,
                                            "normalized entry exceeds dynamic equity cap ({projected_open_usd:.2} > {dynamic_max_notional_usd:.2})"
                                        );
                                    }
                                    let arc_prepared = handles
                                        .arc_trading
                                        .prepare_limit(&handles.arc_market, arc_order)?;
                                    let sent_at_ms = unix_ms()?;
                                    let arc_intent = ArcusLegIntent {
                                        market_id: handles.arc_market.market_id,
                                        client_id: arc_cid.clone(),
                                        side: arc_side,
                                        qty: q,
                                        limit_price: arc_px,
                                        sent_at_us: sent_at_ms.saturating_mul(1_000),
                                        prev_inv_arc: engine.inv_arc(),
                                    };
                                    journal.append(&BasisJournalEvent::IntentOpen {
                                        intent_id: intent_id.clone(),
                                        kind: kind.into(),
                                        arcus_client_id: Some(arc_cid.clone()),
                                        hl_cloid: None,
                                        qty: q,
                                        journal_ms: sent_at_ms,
                                    })?;
                                    let sig = shutdown
                                        .as_mut()
                                        .now_or_never()
                                        .or_else(|| stop.requested().then_some("stop_requested"));
                                    if !v.admit_journaled(
                                        &cfg,
                                        (cfg.require_arcus_cancel_lease && !reduce_only)
                                            .then_some(&dms_supervisor),
                                        sig.is_some(),
                                        &journal,
                                        &intent_id,
                                        &mut engine,
                                    )? {
                                        if let Some(sig) = sig {
                                            drop(arc_prepared);
                                            handle_canary_shutdown(
                                                sig,
                                                &handles,
                                                &cfg,
                                                &journal,
                                                telemetry.as_ref(),
                                                Some(&mut dms_supervisor),
                                            )
                                            .await?;
                                            break;
                                        }
                                        continue;
                                    }
                                    order_budget.record_linked_dispatch(
                                        sent_at_ms,
                                        &[LinkedLimitWeightPair::unit("arcus")],
                                    );
                                    let exec_started = Instant::now();
                                    let arc_res =
                                        handles.arc_trading.submit_limit(arc_prepared).await;
                                    let leg1_ms = exec_started.elapsed().as_secs_f64() * 1_000.0;
                                    let arc_submit = classify_arcus_submit(&arc_res, &arc_cid);
                                    let arc_rate_limited =
                                        is_arcus_rate_limit(&arc_res, &arc_submit);
                                    let arc_halted = update_multi_bucket_submit_budget(
                                        BudgetVenue::Arcus,
                                        kind,
                                        if arc_rate_limited {
                                            unix_ms()?
                                        } else {
                                            sent_at_ms
                                        },
                                        arc_res.is_ok(),
                                        arc_rate_limited,
                                        &mut arcus_order_rate_limited,
                                        &mut order_budget,
                                    );
                                    let (arc_proof_opt, _, _) = verify_single_leg_terminal(
                                        &handles,
                                        &cfg,
                                        &intent_id,
                                        Some((&arc_intent, &arc_submit)),
                                        None,
                                    )
                                    .await?;
                                    let arc_proof = arc_proof_opt
                                        .context("missing Leg 1 Arcus terminal proof")?;
                                    let l1_filled = arc_proof.filled_qty;
                                    let l1_fill_px = arc_proof.avg_price.unwrap_or(arc_px);
                                    let seq_decision = plan_sequential_leg2(
                                        &cfg,
                                        &leg_plan,
                                        l1_filled,
                                        l1_fill_px,
                                        arc_snap,
                                        hl_book,
                                        leg1_ms as i64,
                                    );
                                    let mut hl_halted = false;
                                    let mut hl_leg2_ctx: Option<(HlLegIntent, HlSubmitOutcome)> =
                                        None;
                                    let mut unwind_qty = Decimal::ZERO;
                                    let mut unwind_px: Option<Decimal> = None;
                                    match seq_decision {
                                        SequentialLeg2Decision::SkipHedgeZeroFirstFill => {}
                                        SequentialLeg2Decision::DispatchBoundedHedge {
                                            hedge_is_buy,
                                            qty: target_l2,
                                            hedge_limit_px,
                                            ..
                                        } => {
                                            let q2 = quantize_hl_base_qty(
                                                target_l2,
                                                handles.hl_market.asset.sz_decimals,
                                            )?;
                                            if q2 > Decimal::ZERO {
                                                let hl_order = handles
                                                    .hl_market
                                                    .asset
                                                    .normalize_order(PerpOrder {
                                                        is_buy: hedge_is_buy,
                                                        limit_price: hedge_limit_px,
                                                        size: q2,
                                                        reduce_only,
                                                        time_in_force: HlTif::Ioc,
                                                        client_order_id: Some(hl_cloid.clone()),
                                                    })?;
                                                let wire = OrderWire::new(
                                                    handles.hl_market.asset_id,
                                                    &handles.hl_market.asset,
                                                    &hl_order,
                                                )?;
                                                let hl_action = OrderAction::new(vec![wire])?;
                                                let hl_prepared = handles
                                                    .hl_trading
                                                    .prepare_orders(&hl_action, None)
                                                    .await?;
                                                let l2_sent_ms = unix_ms()?;
                                                let hl_intent = HlLegIntent {
                                                    cloid: hl_cloid.clone(),
                                                    coin: cfg.hl_coin.clone(),
                                                    is_buy: hedge_is_buy,
                                                    qty: q2,
                                                    limit_price: hl_order.limit_price,
                                                    sent_at_ms: l2_sent_ms,
                                                    prev_inv_xyz: engine.inv_xyz(),
                                                };
                                                order_budget.record_linked_dispatch(
                                                    l2_sent_ms,
                                                    &[LinkedLimitWeightPair::unit("hl")],
                                                );
                                                let hl_res = hl_prepared.send().await;
                                                let hl_submit = classify_hl_submit(&hl_res, q2);
                                                let hl_rl = is_hl_rate_limit(&hl_res, &hl_submit);
                                                hl_halted = update_multi_bucket_submit_budget(
                                                    BudgetVenue::Hl,
                                                    "sequential_leg2_hedge",
                                                    if hl_rl { unix_ms()? } else { l2_sent_ms },
                                                    hl_res.is_ok(),
                                                    hl_rl,
                                                    &mut hl_order_rate_limited,
                                                    &mut order_budget,
                                                );
                                                hl_leg2_ctx = Some((hl_intent, hl_submit));
                                            }
                                        }
                                        SequentialLeg2Decision::AbortAndFlattenLeg1 {
                                            flatten_is_buy,
                                            qty: flat_qty,
                                            flatten_limit_px,
                                            reason,
                                            ..
                                        } => {
                                            engine.record_hedge_miss(sent_at_ms as i64);
                                            let flat_cid = journal
                                                .next_arcus_client_order_id()
                                                .map(|id| id.to_string())
                                                .unwrap_or_else(|_| {
                                                    format!("axf{}", uuid::Uuid::new_v4().simple())
                                                });
                                            let flat_px = quantize_arcus_limit_price(
                                                flatten_limit_px,
                                                &handles.arc_market,
                                                flatten_is_buy,
                                            )?;
                                            let flat_side = if flatten_is_buy {
                                                ArcusSide::Buy
                                            } else {
                                                ArcusSide::Sell
                                            };
                                            let flat_order = LimitOrder {
                                                side: flat_side,
                                                quantity: flat_qty,
                                                price: flat_px,
                                                time_in_force: ArcusTif::Ioc,
                                                reduce_only: true,
                                                client_id: &flat_cid,
                                            };
                                            let flat_prepared = handles
                                                .arc_trading
                                                .prepare_limit(&handles.arc_market, flat_order)?;
                                            let flat_sent_ms = unix_ms()?;
                                            order_budget.record_linked_dispatch(
                                                flat_sent_ms,
                                                &[LinkedLimitWeightPair::unit("arcus")],
                                            );
                                            let flat_res = handles
                                                .arc_trading
                                                .submit_limit(flat_prepared)
                                                .await;
                                            let flat_submit =
                                                classify_arcus_submit(&flat_res, &flat_cid);
                                            eprintln!(
                                                "{}",
                                                json!({
                                                    "mode": "canary_warn",
                                                    "event": "sequential_leg1_abort_flatten",
                                                    "intent_id": intent_id,
                                                    "reason": reason,
                                                    "flat_qty": flat_qty.to_string(),
                                                    "flat_submit": format!("{flat_submit:?}"),
                                                })
                                            );
                                            unwind_qty = flat_qty;
                                            unwind_px = Some(flat_px);
                                        }
                                    }
                                    let exec_ms = exec_started.elapsed().as_secs_f64() * 1_000.0;
                                    let finalized = finalize_reconciled_intent(
                                        &handles,
                                        &cfg,
                                        &journal,
                                        telemetry.as_ref(),
                                        &mut engine,
                                        &mut basis,
                                        session_start_equity,
                                        &mut daily_loss,
                                        &mut session_eq,
                                        lease_ok,
                                        kind,
                                        intent_id.clone(),
                                        Some((&arc_intent, &arc_submit)),
                                        hl_leg2_ctx.as_ref().map(|(i, s)| (i, s)),
                                        exec_ms,
                                        Some(&mut halt_gate),
                                    )
                                    .await?;
                                    let l2_q = finalized
                                        .hl_proof
                                        .as_ref()
                                        .map_or(Decimal::ZERO, |p| p.filled_qty);
                                    let l2_px =
                                        finalized.hl_proof.as_ref().and_then(|p| p.avg_price);
                                    let is_rec = ImplementationShortfallRecord::compute(
                                        &ImplementationShortfallInput {
                                            intent_id: intent_id.clone(),
                                            execution_mode: cfg.execution_mode,
                                            direction_arcus_buy,
                                            leg1_venue: BasisVenue::Arcus,
                                            leg2_venue: BasisVenue::Hyperliquid,
                                            leg1_is_buy: direction_arcus_buy,
                                            target_qty: q,
                                            leg1_signal_px: arc_touch,
                                            leg2_signal_px: hl_touch,
                                            leg1_arrival_px: arc_touch,
                                            leg2_arrival_px: hl_touch,
                                            leg1_filled_qty: l1_filled,
                                            leg1_fill_px: Some(l1_fill_px),
                                            leg2_filled_qty: l2_q,
                                            leg2_fill_px: l2_px,
                                            orphan_unwind_qty: unwind_qty,
                                            orphan_unwind_px: unwind_px,
                                            leg1_fee_rate: arcus_fee_rate,
                                            leg2_fee_rate: hl_fee_rate,
                                            orphan_unwind_fee_rate: arcus_fee_rate,
                                            funding_net_usd: 0.0,
                                            signal_ts_ms: eval_now_ms,
                                            arrival_ts_ms: sent_at_ms,
                                            recorded_ms: unix_ms()?,
                                        },
                                    );
                                    emit_is_record(&is_rec);
                                    if l1_filled > Decimal::ZERO {
                                        pending_markouts.push_back(PendingMarkoutRecord {
                                            record: is_rec,
                                            leg1_is_buy: direction_arcus_buy,
                                            leg1_fill_px: Some(l1_fill_px),
                                            leg2_fill_px: l2_px,
                                            fill_ms: sent_at_ms,
                                        });
                                    }
                                    let mtm_breached = engine.update_mtm_equity(session_eq);
                                    persist_mtm_stop(&engine, &mut mtm_store)?;
                                    if mtm_breached {
                                        let _ = halt_gate.record_sticky_breach(
                                            sent_at_ms as i64,
                                            format!(
                                                "mtm_equity_stop_loss: session_eq={session_eq:.4}"
                                            ),
                                        );
                                    }
                                    cached_account = None;
                                    last_snapshot_at = Instant::now();
                                    if arc_halted || hl_halted {
                                        let halt_reason = if arc_halted {
                                            "arcus_rate_limited"
                                        } else {
                                            "hl_rate_limited"
                                        };
                                        let _ = halt_gate.record_halt(
                                            sent_at_ms as i64,
                                            PersistentHaltGate::classify_error(halt_reason),
                                        );
                                        return Err(halt_canary_on_budget(
                                            halt_reason,
                                            &handles,
                                            &cfg,
                                            &journal,
                                            telemetry.as_ref(),
                                            Some(arc_snap),
                                            session_eq,
                                            session_start_equity,
                                            &daily_loss,
                                            &engine,
                                            lease_ok,
                                            Some(&mut dms_supervisor),
                                        )
                                        .await);
                                    }
                                } else {
                                    // Hyperliquid Leg 1 first (when fees reverse).
                                    let hl_order =
                                        handles.hl_market.asset.normalize_order(PerpOrder {
                                            is_buy: !direction_arcus_buy,
                                            limit_price: xyz_limit_px,
                                            size: q,
                                            reduce_only,
                                            time_in_force: HlTif::Ioc,
                                            client_order_id: Some(hl_cloid.clone()),
                                        })?;
                                    let wire = OrderWire::new(
                                        handles.hl_market.asset_id,
                                        &handles.hl_market.asset,
                                        &hl_order,
                                    )?;
                                    let hl_action = OrderAction::new(vec![wire])?;
                                    let hl_prepared =
                                        handles.hl_trading.prepare_orders(&hl_action, None).await?;
                                    let sent_at_ms = unix_ms()?;
                                    let hl_intent = HlLegIntent {
                                        cloid: hl_cloid.clone(),
                                        coin: cfg.hl_coin.clone(),
                                        is_buy: !direction_arcus_buy,
                                        qty: q,
                                        limit_price: hl_order.limit_price,
                                        sent_at_ms,
                                        prev_inv_xyz: engine.inv_xyz(),
                                    };
                                    journal.append(&BasisJournalEvent::IntentOpen {
                                        intent_id: intent_id.clone(),
                                        kind: kind.into(),
                                        arcus_client_id: None,
                                        hl_cloid: Some(hl_cloid),
                                        qty: q,
                                        journal_ms: sent_at_ms,
                                    })?;
                                    let sig = shutdown
                                        .as_mut()
                                        .now_or_never()
                                        .or_else(|| stop.requested().then_some("stop_requested"));
                                    if !v.admit_journaled(
                                        &cfg,
                                        (cfg.require_arcus_cancel_lease && !reduce_only)
                                            .then_some(&dms_supervisor),
                                        sig.is_some(),
                                        &journal,
                                        &intent_id,
                                        &mut engine,
                                    )? {
                                        if let Some(sig) = sig {
                                            drop(hl_prepared);
                                            handle_canary_shutdown(
                                                sig,
                                                &handles,
                                                &cfg,
                                                &journal,
                                                telemetry.as_ref(),
                                                Some(&mut dms_supervisor),
                                            )
                                            .await?;
                                            break;
                                        }
                                        continue;
                                    }
                                    order_budget.record_linked_dispatch(
                                        sent_at_ms,
                                        &[LinkedLimitWeightPair::unit("hl")],
                                    );
                                    let exec_started = Instant::now();
                                    let hl_res = hl_prepared.send().await;
                                    let leg1_ms = exec_started.elapsed().as_secs_f64() * 1_000.0;
                                    let hl_submit = classify_hl_submit(&hl_res, q);
                                    let hl_rl = is_hl_rate_limit(&hl_res, &hl_submit);
                                    let hl_halted = update_multi_bucket_submit_budget(
                                        BudgetVenue::Hl,
                                        kind,
                                        if hl_rl { unix_ms()? } else { sent_at_ms },
                                        hl_res.is_ok(),
                                        hl_rl,
                                        &mut hl_order_rate_limited,
                                        &mut order_budget,
                                    );
                                    let (_, hl_proof_opt, _) = verify_single_leg_terminal(
                                        &handles,
                                        &cfg,
                                        &intent_id,
                                        None,
                                        Some((&hl_intent, &hl_submit)),
                                    )
                                    .await?;
                                    let hl_proof =
                                        hl_proof_opt.context("missing Leg 1 HL terminal proof")?;
                                    let l1_filled = hl_proof.filled_qty;
                                    let l1_fill_px =
                                        hl_proof.avg_price.unwrap_or(hl_order.limit_price);
                                    let mut arc_halted = false;
                                    let mut arc_leg2_ctx: Option<(
                                        ArcusLegIntent,
                                        ArcusSubmitOutcome,
                                    )> = None;
                                    if let SequentialLeg2Decision::DispatchBoundedHedge {
                                        hedge_is_buy,
                                        qty: target_l2,
                                        hedge_limit_px,
                                        ..
                                    } = plan_sequential_leg2(
                                        &cfg,
                                        &leg_plan,
                                        l1_filled,
                                        l1_fill_px,
                                        arc_snap,
                                        hl_book,
                                        leg1_ms as i64,
                                    ) {
                                        let arc_l2_px = quantize_arcus_limit_price(
                                            hedge_limit_px,
                                            &handles.arc_market,
                                            hedge_is_buy,
                                        )?;
                                        let arc_l2_side = if hedge_is_buy {
                                            ArcusSide::Buy
                                        } else {
                                            ArcusSide::Sell
                                        };
                                        let arc_order = LimitOrder {
                                            side: arc_l2_side,
                                            quantity: target_l2,
                                            price: arc_l2_px,
                                            time_in_force: ArcusTif::Ioc,
                                            reduce_only,
                                            client_id: &arc_cid,
                                        };
                                        let arc_prepared = handles
                                            .arc_trading
                                            .prepare_limit(&handles.arc_market, arc_order)?;
                                        let l2_sent_ms = unix_ms()?;
                                        let arc_intent = ArcusLegIntent {
                                            market_id: handles.arc_market.market_id,
                                            client_id: arc_cid.clone(),
                                            side: arc_l2_side,
                                            qty: target_l2,
                                            limit_price: arc_l2_px,
                                            sent_at_us: l2_sent_ms.saturating_mul(1_000),
                                            prev_inv_arc: engine.inv_arc(),
                                        };
                                        order_budget.record_linked_dispatch(
                                            l2_sent_ms,
                                            &[LinkedLimitWeightPair::unit("arcus")],
                                        );
                                        let arc_res =
                                            handles.arc_trading.submit_limit(arc_prepared).await;
                                        let arc_submit = classify_arcus_submit(&arc_res, &arc_cid);
                                        let arc_rl = is_arcus_rate_limit(&arc_res, &arc_submit);
                                        arc_halted = update_multi_bucket_submit_budget(
                                            BudgetVenue::Arcus,
                                            "sequential_leg2_hedge",
                                            if arc_rl { unix_ms()? } else { l2_sent_ms },
                                            arc_res.is_ok(),
                                            arc_rl,
                                            &mut arcus_order_rate_limited,
                                            &mut order_budget,
                                        );
                                        arc_leg2_ctx = Some((arc_intent, arc_submit));
                                    }
                                    let exec_ms = exec_started.elapsed().as_secs_f64() * 1_000.0;
                                    let finalized = finalize_reconciled_intent(
                                        &handles,
                                        &cfg,
                                        &journal,
                                        telemetry.as_ref(),
                                        &mut engine,
                                        &mut basis,
                                        session_start_equity,
                                        &mut daily_loss,
                                        &mut session_eq,
                                        lease_ok,
                                        kind,
                                        intent_id.clone(),
                                        arc_leg2_ctx.as_ref().map(|(i, s)| (i, s)),
                                        Some((&hl_intent, &hl_submit)),
                                        exec_ms,
                                        Some(&mut halt_gate),
                                    )
                                    .await?;
                                    let l2_q = finalized
                                        .arc_proof
                                        .as_ref()
                                        .map_or(Decimal::ZERO, |p| p.filled_qty);
                                    let l2_px =
                                        finalized.arc_proof.as_ref().and_then(|p| p.avg_price);
                                    let is_rec = ImplementationShortfallRecord::compute(
                                        &ImplementationShortfallInput {
                                            intent_id,
                                            execution_mode: cfg.execution_mode,
                                            direction_arcus_buy,
                                            leg1_venue: BasisVenue::Hyperliquid,
                                            leg2_venue: BasisVenue::Arcus,
                                            leg1_is_buy: !direction_arcus_buy,
                                            target_qty: q,
                                            leg1_signal_px: hl_touch,
                                            leg2_signal_px: arc_touch,
                                            leg1_arrival_px: hl_touch,
                                            leg2_arrival_px: arc_touch,
                                            leg1_filled_qty: l1_filled,
                                            leg1_fill_px: Some(l1_fill_px),
                                            leg2_filled_qty: l2_q,
                                            leg2_fill_px: l2_px,
                                            orphan_unwind_qty: Decimal::ZERO,
                                            orphan_unwind_px: None,
                                            leg1_fee_rate: hl_fee_rate,
                                            leg2_fee_rate: arcus_fee_rate,
                                            orphan_unwind_fee_rate: hl_fee_rate,
                                            funding_net_usd: 0.0,
                                            signal_ts_ms: eval_now_ms,
                                            arrival_ts_ms: sent_at_ms,
                                            recorded_ms: unix_ms()?,
                                        },
                                    );
                                    emit_is_record(&is_rec);
                                    cached_account = None;
                                    last_snapshot_at = Instant::now();
                                    if arc_halted || hl_halted {
                                        let halt_reason = if arc_halted {
                                            "arcus_rate_limited"
                                        } else {
                                            "hl_rate_limited"
                                        };
                                        return Err(halt_canary_on_budget(
                                            halt_reason,
                                            &handles,
                                            &cfg,
                                            &journal,
                                            telemetry.as_ref(),
                                            Some(arc_snap),
                                            session_eq,
                                            session_start_equity,
                                            &daily_loss,
                                            &engine,
                                            lease_ok,
                                            Some(&mut dms_supervisor),
                                        )
                                        .await);
                                    }
                                }
                            }
                        }
                    } else {
                        bail!("pair action quantized to zero size ({qty}) despite preflight guard");
                    }
                }
            }
        }

        if last_snapshot_at.elapsed() >= Duration::from_secs(5) {
            emit_basis_snapshot(
                telemetry.as_ref(),
                &cfg,
                session_eq,
                session_start_equity,
                &daily_loss,
                &engine,
                arc_snap,
                lease_ok,
                false,
            );
            last_snapshot_at = Instant::now();
        }

        tokio::select! {
            biased;
            sig = &mut shutdown => {
                handle_canary_shutdown(
                    sig,
                    &handles,
                    &cfg,
                    &journal,
                    telemetry.as_ref(),
                    Some(&mut dms_supervisor),
                )
                .await?;
                break;
            }
            _ = tokio::time::sleep(Duration::from_millis(cfg.poll_interval_ms)) => {}
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    match parse_command(&args)? {
        Command::Check { config } => run_check(&config),
        Command::ProbePublic {
            samples,
            arcus_symbol,
            hl_dex,
            hl_coin,
        } => run_probe_public(samples, &arcus_symbol, &hl_dex, &hl_coin).await,
        Command::Shadow {
            config,
            duration_secs,
            env,
        } => run_shadow(&config, duration_secs, env.as_deref()).await,
        Command::CanaryPreflight { config, env_path } => {
            let cfg = load_config(&config)?;
            let handles = load_and_preflight(&cfg, &env_path, false).await?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "preflight": "OK",
                    "network": cfg.network,
                    "arcus_symbol": handles.arc_market.market_display_name,
                    "hl_coin": handles.hl_market.asset.name,
                    "hl_using_vault": handles.hl_using_vault,
                    "inv_arc": handles.inv_arc.to_string(),
                    "inv_xyz": handles.inv_xyz.to_string(),
                    "hl_equity_usd": handles.hl_equity.to_string(),
                }))?
            );
            Ok(())
        }
        Command::CanaryLive { config, env_path } => run_canary_live(&config, &env_path).await,
        Command::ManualUnlock { config, reason } => run_manual_unlock(&config, &reason),
    }
}

fn persist_mtm_stop(engine: &ArcusXyzBasisEngine, store: &mut MtmStopStore) -> Result<()> {
    match engine.mtm_stop_state() {
        Some(stop) => store.persist_if_changed(stop),
        None => Ok(()),
    }
}

fn run_manual_unlock(config_path: &Path, reason: &str) -> Result<()> {
    let cfg = load_config(config_path)?;
    // Hold the live canary's daily-loss lock for the whole unlock, so a running canary makes the
    // unlock fail instead of racing the halt file it is still reading and writing.
    let guard_lock_path = append_path_suffix(&cfg.daily_loss_state_path, ".lock");
    let _guard_lock = aleph_tx::strategy::arcus_xyz_basis::lock_state_file(&guard_lock_path)
        .context(
            "refusing manual unlock: live canary state lock is held (stop the canary first)",
        )?;
    let halt_path = effective_halt_state_path(&cfg);
    let mut gate = PersistentHaltGate::open(Some(halt_path.clone()))?;
    let prior_reason = gate.sticky_reason().map(str::to_owned);
    if prior_reason.is_none() {
        // Nothing to unlock: keep the existing halt record and MTM state untouched.
        let record = json!({
            "status": "no_active_sticky_halt",
            "halt_state_path": halt_path.display().to_string(),
        });
        println!("{}", serde_json::to_string_pretty(&record)?);
        return Ok(());
    }
    let now_ms = unix_ms()? as i64;
    gate.manual_unlock(now_ms, reason)?;
    let archived_mtm = MtmStopStore::archive_on_unlock(&cfg, now_ms)?;
    let record = json!({
        "status": "unlocked",
        "halt_state_path": halt_path.display().to_string(),
        "prior_sticky_reason": prior_reason,
        "unlocked_at_ms": now_ms,
        "reason": reason,
        "archived_mtm_stop_path": archived_mtm.as_ref().map(|p| p.display().to_string()),
    });
    eprintln!(
        "{}",
        json!({"mode": "operator", "event": "manual_unlock", "detail": record})
    );
    println!("{}", serde_json::to_string_pretty(&record)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aleph_tx::execution::epoch_sidecar_path;

    #[tokio::test]
    async fn invalid_arcus_quantity_blocks_either_leg_from_dispatch() {
        let address = format!("0x{}", "11".repeat(20));
        let signer = ArcusSigner::new(SigningKey::from_bytes(&[7; 32]), &address, 0).unwrap();
        let trader = ArcusTrading::new(ArcusNetwork::Testnet, signer).unwrap();
        let market: ArcusMarket = serde_json::from_value(json!({"marketId":1,"marketDisplayName":"SYN-USD",
            "status":"ONLINE","type":"PERPETUAL","baseAsset":"SYN","quoteAsset":"USD","tickSize":"0.01",
            "stepSize":"0.01","minOrderSize":"0.01","maxOrderSize":"10","minOrderNotional":"5"})).unwrap();
        let mut hedge_prepared = false;
        let pair = prepare_pair(
            &trader,
            &market,
            LimitOrder {
                side: ArcusSide::Buy,
                quantity: 11.into(),
                price: 100.into(),
                time_in_force: ArcusTif::Ioc,
                reduce_only: false,
                client_id: "synthetic",
            },
            async {
                hedge_prepared = true;
                Ok(())
            },
        )
        .await;
        assert!(pair.is_err());
        assert!(!hedge_prepared);
    }

    #[test]
    fn normal_start_requires_both_positions_flat() {
        for (a, h) in [(1, 0), (0, -1), (1, -1)] {
            assert!(validate_flat_start(a.into(), h.into()).is_err());
        }
        assert!(validate_flat_start(Decimal::ZERO, Decimal::ZERO).is_ok());
    }

    #[tokio::test]
    async fn dispatch_after_slow_book_read_or_journal_delay_rechecks_every_gate() {
        let cfg: ArcusXyzBasisConfig =
            toml::from_str(include_str!("../../config.arcus_xyz_basis.example.toml")).unwrap();
        let mono = Instant::now();
        let now = 100_000;
        let v = Valuation {
            sampled_at: mono,
            sampled_ms: now,
            arc: ArcusBookSnapshot {
                source_ms: now,
                receipt_ms: now,
                bid_px: 100.into(),
                ask_px: 101.into(),
                bid_sz: Decimal::ONE,
                ask_sz: Decimal::ONE,
            },
            hl: hyperliquid::ValidatedBook::from_bbo(hyperliquid::BestBidAsk {
                coin: "xyz:SYN".into(),
                timestamp_ms: now,
                bid: 100.into(),
                ask: 101.into(),
                bid_size: Decimal::ONE,
                ask_size: Decimal::ONE,
            }),
            hl_rx: now,
            account: VenueSnapshot {
                core_time: now,
                hl_account_time_ms: now,
                hl_equity: 100.into(),
                arc_equity: 100.into(),
                hl_margin_used: Decimal::ZERO,
                hl_liq_px: None,
                hl_oracle_px: None,
                hl_market: None,
                inv_arc: Decimal::ZERO,
                inv_xyz: Decimal::ZERO,
            },
        };
        assert!(v.admits(&cfg, now, mono, true, false));
        assert!(!v.admits(&cfg, now, mono, false, false));
        assert!(!v.admits(&cfg, now, mono + Duration::from_millis(251), true, false));
        let stop = StopLatch::default();
        let (sender, response) = tokio::sync::oneshot::channel();
        let requested = stop.requested.clone();
        tokio::spawn(async move {
            requested.store(true, std::sync::atomic::Ordering::SeqCst);
            sender
                .send(v)
                .unwrap_or_else(|_| panic!("book receiver closed"));
        });
        let mut v = response.await.unwrap();
        let mut submissions = 0;
        if v.admits(&cfg, now, mono, true, stop.requested()) {
            submissions += 1;
        }
        assert_eq!(submissions, 0);
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let journal = BasisJournal::open_and_check_restart(path.clone()).unwrap();
        let mut engine = ArcusXyzBasisEngine::new(cfg.clone()).unwrap();
        journal
            .append(&BasisJournalEvent::IntentOpen {
                intent_id: "delayed".into(),
                kind: "entry_pair".into(),
                arcus_client_id: None,
                hl_cloid: None,
                qty: Decimal::ONE,
                journal_ms: now,
            })
            .unwrap();
        assert!(BasisJournal::check_clean_restart(&path).is_err());
        assert!(
            !v.admit_journaled(
                &cfg,
                None,
                stop.requested(),
                &journal,
                "delayed",
                &mut engine
            )
            .unwrap()
        );
        drop(journal);
        assert!(BasisJournal::open_and_check_restart(path.clone()).is_ok());
        fs::remove_file(&path).unwrap();
        let _ = fs::remove_file(epoch_sidecar_path(&path));
        v.account.hl_account_time_ms = 1;
        assert!(!v.admits(&cfg, now, mono, true, false));
    }

    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn cli_rejects_live_canary_without_explicit_confirmation() {
        let missing_confirm = vec![
            "--canary".into(),
            "cfg.toml".into(),
            "--env".into(),
            ".env".into(),
        ];
        assert!(parse_command(&missing_confirm).is_err());

        let confirmed = vec![
            "--canary".into(),
            "cfg.toml".into(),
            "--env".into(),
            ".env".into(),
            "--confirm-live-canary".into(),
        ];
        assert_eq!(
            parse_command(&confirmed).unwrap(),
            Command::CanaryLive {
                config: PathBuf::from("cfg.toml"),
                env_path: PathBuf::from(".env"),
            }
        );

        let probe = vec!["--probe-public".into(), "--samples".into(), "3".into()];
        assert_eq!(
            parse_command(&probe).unwrap(),
            Command::ProbePublic {
                samples: 3,
                arcus_symbol: "ANT-USD".into(),
                hl_dex: "xyz".into(),
                hl_coin: "xyz:ANT".into(),
            }
        );
    }

    #[test]
    fn example_profile_validates_for_check_and_blocks_live_while_dry_run() {
        let cfg = load_config(Path::new("config.arcus_xyz_basis.example.toml")).unwrap();
        assert!(cfg.dry_run);
        assert!(cfg.validate_canary_caps().is_err());
    }

    #[test]
    fn hl_trading_account_prefers_non_empty_vault_and_falls_back_to_master() {
        let master = "0x1111111111111111111111111111111111111111";
        let vault = "0x2222222222222222222222222222222222222222";
        assert_eq!(
            resolve_hl_trading_account(master, None),
            (None, master.to_owned())
        );
        assert_eq!(
            resolve_hl_trading_account(master, Some("   ")),
            (None, master.to_owned())
        );
        assert_eq!(
            resolve_hl_trading_account(master, Some(vault)),
            (Some(vault.to_owned()), vault.to_owned())
        );
    }

    #[tokio::test]
    async fn retry_with_backoff_recovers_after_transient_errors_and_surfaces_final_err() {
        let calls = AtomicUsize::new(0);
        let recovered = retry_with_backoff(4, 1, || {
            let attempt = calls.fetch_add(1, Ordering::SeqCst);
            async move {
                if attempt < 2 {
                    bail!("transient {attempt}");
                }
                Ok(42_usize)
            }
        })
        .await
        .unwrap();
        assert_eq!(recovered, 42);
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        let err_calls = AtomicUsize::new(0);
        let err = retry_with_backoff::<usize, _, _>(3, 1, || {
            let attempt = err_calls.fetch_add(1, Ordering::SeqCst);
            async move { bail!("fatal {attempt}") }
        })
        .await
        .unwrap_err();
        assert_eq!(err_calls.load(Ordering::SeqCst), 3);
        assert!(err.to_string().contains("fatal 2"));
    }

    #[test]
    fn build_xyz_hedge_fill_record_handles_buy_sell_fill_avg_and_zero_delta() {
        let cfg: ArcusXyzBasisConfig =
            toml::from_str(include_str!("../../config.arcus_xyz_basis.example.toml")).unwrap();
        let hl_fee_rate = cfg.hl_fee_rate(false);
        assert!(
            build_xyz_hedge_fill_record(
                "0x01".into(),
                Decimal::ZERO,
                None,
                Decimal::new(100, 0),
                Decimal::ZERO,
                hl_fee_rate,
            )
            .is_none()
        );

        let buy = build_xyz_hedge_fill_record(
            "0x02".into(),
            Decimal::new(5, 1),
            None,
            Decimal::new(100, 0),
            Decimal::new(5, 1),
            hl_fee_rate,
        )
        .unwrap();
        assert_eq!(buy.venue, "hyperliquid_xyz");
        assert_eq!(buy.side, "buy");
        assert_eq!(buy.price_source, "limit");
        assert_eq!(buy.fee_source, "configured_rate");
        assert!((buy.size - 0.5).abs() < 1e-12);
        assert!((buy.fee - 0.5 * 100.0 * hl_fee_rate).abs() < 1e-12);

        let sell = build_xyz_hedge_fill_record(
            "0x03".into(),
            Decimal::new(-25, 2),
            Some(Decimal::new(795, 1)),
            Decimal::new(80, 0),
            Decimal::new(25, 2),
            hl_fee_rate,
        )
        .unwrap();
        assert_eq!(sell.side, "sell");
        assert_eq!(sell.price_source, "fill");
        assert!((sell.price - 79.5).abs() < 1e-12);
        assert!((sell.size - 0.25).abs() < 1e-12);
        assert!((sell.position_after - 0.25).abs() < 1e-12);
    }

    #[test]
    fn is_fatal_verify_error_covers_resting_and_identity_limit_keywords() {
        assert!(is_fatal_verify_error(
            &HlSubmitOutcome::UnexpectedResting { order_id: 1 },
            "anything"
        ));
        for msg in [
            "Arcus fill client ID differs from the journaled intent",
            "Arcus fill t1 exceeded the journaled IOC limit",
            "Arcus fills sum conflicts / conflicting order",
            "Arcus fill t1 has non-positive size/price",
            "Arcus fill for order o1 has empty trade_id",
        ] {
            assert!(
                is_fatal_verify_error(&HlSubmitOutcome::CanceledAck, msg),
                "expected fatal keyword match for: {msg}"
            );
        }
        assert!(!is_fatal_verify_error(
            &HlSubmitOutcome::CanceledAck,
            "temporary HTTP 503 service unavailable"
        ));
    }

    #[test]
    fn should_refresh_account_enforces_interval_and_monotonic_bounds() {
        let t0 = Instant::now();
        assert!(should_refresh_account(None, t0, 1_000));
        assert!(!should_refresh_account(Some(t0), t0, 1_000));
        assert!(!should_refresh_account(
            Some(t0),
            t0 + Duration::from_millis(999),
            1_000
        ));
        assert!(should_refresh_account(
            Some(t0),
            t0 + Duration::from_millis(1_000),
            1_000
        ));
        assert!(should_refresh_account(
            Some(t0),
            t0 + Duration::from_millis(2_500),
            1_000
        ));
        assert!(!should_refresh_account(
            Some(t0 + Duration::from_millis(50)),
            t0,
            1_000
        ));
        assert!(should_refresh_account(Some(t0), t0, 0));
    }

    #[test]
    fn classify_poll_error_maps_known_static_reasons_and_redacts_unknown() {
        for reason in KNOWN_POLL_REASONS {
            let direct = anyhow::anyhow!("{reason}");
            assert_eq!(classify_poll_error(&direct), *reason);
            let wrapped = anyhow::anyhow!("{reason}").context("outer poll failure");
            assert_eq!(classify_poll_error(&wrapped), *reason);
        }
        let sensitive = anyhow::anyhow!(
            "HTTP 429 from https://example.invalid/info?user=0x1111 header x-secret=abc"
        );
        assert_eq!(classify_poll_error(&sensitive), "poll_failed");
    }

    #[test]
    fn cached_account_freshness_respects_spread_and_post_reconcile_book_age() {
        let cfg: ArcusXyzBasisConfig =
            toml::from_str(include_str!("../../config.arcus_xyz_basis.example.toml")).unwrap();
        let now = 100_000_u64;
        let mut v = Valuation {
            sampled_at: Instant::now(),
            sampled_ms: now,
            arc: ArcusBookSnapshot {
                source_ms: now,
                receipt_ms: now,
                bid_px: 100.into(),
                ask_px: 101.into(),
                bid_sz: Decimal::ONE,
                ask_sz: Decimal::ONE,
            },
            hl: hyperliquid::ValidatedBook::from_bbo(hyperliquid::BestBidAsk {
                coin: "xyz:ANT".into(),
                timestamp_ms: now,
                bid: 100.into(),
                ask: 101.into(),
                bid_size: Decimal::ONE,
                ask_size: Decimal::ONE,
            }),
            hl_rx: now,
            account: VenueSnapshot {
                core_time: now - cfg.account_refresh_interval_ms,
                inv_arc: Decimal::ZERO,
                inv_xyz: Decimal::ZERO,
                hl_equity: 100.into(),
                arc_equity: 100.into(),
                hl_margin_used: Decimal::ZERO,
                hl_liq_px: None,
                hl_oracle_px: None,
                hl_market: None,
                hl_account_time_ms: now - cfg.account_refresh_interval_ms,
            },
        };
        assert!(v.fresh(&cfg, now).is_ok());

        v.arc.source_ms = now + 1_500;
        let skew_err = v.fresh(&cfg, now).unwrap_err();
        assert_eq!(
            classify_poll_error(&skew_err),
            "legs and account valuation times are too far apart"
        );

        v.arc.source_ms = now;
        v.account.core_time = now + 251;
        v.account.hl_account_time_ms = now + 251;
        let aged_err = v.fresh(&cfg, now + 251).unwrap_err();
        assert_eq!(classify_poll_error(&aged_err), "stale_arcus_book");
    }

    #[test]
    fn classify_intent_maps_entries_exits_and_residual_hedges() {
        assert_eq!(classify_intent(&BasisAction::Hold { reason: "idle" }), None);
        assert_eq!(
            classify_intent(&BasisAction::EnterPairIoc {
                direction_arcus_buy: true,
                qty: Decimal::ONE,
                arcus_limit_px: Decimal::new(100, 0),
                xyz_limit_px: Decimal::new(100, 0),
                raw_edge_bp: 12.0,
                req_edge_bp: 10.0,
                brake_scale: 1.0,
            }),
            Some(OrderIntentClass::RiskIncreasingEntry)
        );
        assert_eq!(
            classify_intent(&BasisAction::ExitPairIoc {
                direction_arcus_buy: false,
                qty: Decimal::ONE,
                arcus_limit_px: Decimal::new(100, 0),
                xyz_limit_px: Decimal::new(100, 0),
                timed_out: false,
            }),
            Some(OrderIntentClass::ReduceOnlyExit)
        );
        assert_eq!(
            classify_intent(&BasisAction::HedgeResidualXyz {
                is_buy: true,
                qty: Decimal::ONE,
                limit_price: Decimal::new(100, 0),
                reduce_only: true,
            }),
            Some(OrderIntentClass::EmergencyHedge)
        );
        assert_eq!(
            classify_intent(&BasisAction::HedgeResidualXyz {
                is_buy: false,
                qty: Decimal::ONE,
                limit_price: Decimal::new(100, 0),
                reduce_only: false,
            }),
            Some(OrderIntentClass::EmergencyHedge)
        );
    }

    #[test]
    fn admit_dual_venue_intent_handles_soft_cap_cooldown_exemptions_and_halt() {
        let cfg = aleph_tx::order_budget::OrderBudgetConfig {
            window_ms: 60_000,
            max_weight_per_window: 10,
            entry_soft_cap_pct: 80, // soft_limit = 8
            cooldown_ms_on_rate_limit: 15_000,
            max_consecutive_rate_limits_before_halt: 5,
        };
        let mut arcus = VenueOrderBudget::new(cfg).unwrap();
        let mut hl = VenueOrderBudget::new(cfg).unwrap();

        assert_eq!(
            admit_dual_venue_intent(
                &mut arcus,
                &mut hl,
                1_000,
                OrderIntentClass::RiskIncreasingEntry
            ),
            DualBudgetOutcome::Allow
        );

        // Soft cap reached on Arcus (8/10 used): entry skipped, exit & hedge still allowed.
        arcus.record_dispatch(1_000, 8);
        assert_eq!(
            admit_dual_venue_intent(
                &mut arcus,
                &mut hl,
                1_100,
                OrderIntentClass::RiskIncreasingEntry
            ),
            DualBudgetOutcome::SkipEntry {
                venue: "arcus",
                decision: BudgetDecision::BlockedSoftCap {
                    used_weight: 8,
                    soft_limit: 8,
                },
            }
        );
        assert_eq!(
            admit_dual_venue_intent(&mut arcus, &mut hl, 1_100, OrderIntentClass::ReduceOnlyExit),
            DualBudgetOutcome::Allow
        );
        assert_eq!(
            admit_dual_venue_intent(&mut arcus, &mut hl, 1_100, OrderIntentClass::EmergencyHedge),
            DualBudgetOutcome::Allow
        );

        // Window expires -> entry allowed again; then HL rate limit triggers cooldown.
        assert!(!hl.record_rate_limit(70_000));
        assert_eq!(
            admit_dual_venue_intent(
                &mut arcus,
                &mut hl,
                75_000,
                OrderIntentClass::RiskIncreasingEntry
            ),
            DualBudgetOutcome::SkipEntry {
                venue: "hl",
                decision: BudgetDecision::BlockedCooldown {
                    remaining_ms: 10_000,
                },
            }
        );
        assert_eq!(
            admit_dual_venue_intent(
                &mut arcus,
                &mut hl,
                75_000,
                OrderIntentClass::ReduceOnlyExit
            ),
            DualBudgetOutcome::Allow
        );
        assert_eq!(
            admit_dual_venue_intent(
                &mut arcus,
                &mut hl,
                75_000,
                OrderIntentClass::EmergencyHedge
            ),
            DualBudgetOutcome::Allow
        );

        // Cooldown expires cleanly.
        assert_eq!(
            admit_dual_venue_intent(
                &mut arcus,
                &mut hl,
                85_000,
                OrderIntentClass::RiskIncreasingEntry
            ),
            DualBudgetOutcome::Allow
        );

        // 5 consecutive rate limits escalate to HaltRequired for entries while exits/hedges stay Allow.
        hl.record_success();
        for i in 0..4 {
            assert!(!hl.record_rate_limit(90_000 + i * 100));
        }
        assert!(hl.record_rate_limit(90_500));
        assert_eq!(
            admit_dual_venue_intent(
                &mut arcus,
                &mut hl,
                90_600,
                OrderIntentClass::RiskIncreasingEntry
            ),
            DualBudgetOutcome::HaltRequired { venue: "hl" }
        );
        assert_eq!(
            admit_dual_venue_intent(
                &mut arcus,
                &mut hl,
                90_600,
                OrderIntentClass::ReduceOnlyExit
            ),
            DualBudgetOutcome::Allow
        );
        assert_eq!(
            admit_dual_venue_intent(
                &mut arcus,
                &mut hl,
                90_600,
                OrderIntentClass::EmergencyHedge
            ),
            DualBudgetOutcome::Allow
        );
    }

    #[test]
    fn rate_limit_helpers_detect_venue_errors_and_venue_tags() {
        let arc_err: Result<ArcusOrderReceipt> = Err(anyhow::anyhow!("HTTP 429 Too Many Requests"));
        let arc_out = classify_arcus_submit(&arc_err, "cid");
        assert!(is_arcus_rate_limit(&arc_err, &arc_out));

        let hl_err: Result<Vec<HlExecutionStatus>> =
            Err(anyhow::anyhow!("Too many cumulative requests: rate limit"));
        let hl_out = classify_hl_submit(&hl_err, Decimal::ONE);
        assert!(is_hl_rate_limit(&hl_err, &hl_out));

        let tagged =
            tag_venue_err(BudgetVenue::Arcus, anyhow::anyhow!("HTTP 429")).context("outer context");
        assert_eq!(venue_from_error(&tagged), Some(BudgetVenue::Arcus));
        assert!(looks_like_rate_limit_error(&format!("{tagged:#}")));
    }

    #[test]
    fn shm_book_feed_reads_valid_bbo_and_depth_and_falls_back_on_stale_slot() {
        use aleph_tx::shm_depth_reader::DEPTH_MAGIC_V12;
        use aleph_tx::shm_reader::{NUM_EXCHANGES, NUM_SYMBOLS, SHM_MAGIC_V12};

        struct TempFileGuard(PathBuf);
        impl Drop for TempFileGuard {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
            }
        }

        let dir = std::env::temp_dir();
        let uid = uuid::Uuid::new_v4();
        let bbo_path = dir.join(format!("test_bbo_{uid}.shm"));
        let depth_path = dir.join(format!("test_depth_{uid}.shm"));
        let _bbo_guard = TempFileGuard(bbo_path.clone());
        let _depth_guard = TempFileGuard(depth_path.clone());

        let version_hdr = NUM_SYMBOLS * 8;
        let bbo_total = version_hdr + NUM_SYMBOLS * NUM_EXCHANGES * 64;
        let mut bbo_buf = vec![0_u8; bbo_total];
        bbo_buf[version_hdr + 48..version_hdr + 64].copy_from_slice(&SHM_MAGIC_V12);

        let now_ms: u64 = 1_700_000_000_000;
        let write_bbo_slot = |buf: &mut [u8], exch: u8, ts_ns: u64, bid: f64, ask: f64| {
            let off = version_hdr + usize::from(exch) * 64;
            buf[off..off + 4].copy_from_slice(&2_u32.to_le_bytes());
            buf[off + 4] = 1;
            buf[off + 5] = exch;
            buf[off + 6..off + 8].copy_from_slice(&0_u16.to_le_bytes());
            buf[off + 8..off + 16].copy_from_slice(&ts_ns.to_le_bytes());
            buf[off + 16..off + 24].copy_from_slice(&bid.to_le_bytes());
            buf[off + 24..off + 32].copy_from_slice(&5.0_f64.to_le_bytes());
            buf[off + 32..off + 40].copy_from_slice(&ask.to_le_bytes());
            buf[off + 40..off + 48].copy_from_slice(&4.0_f64.to_le_bytes());
        };
        write_bbo_slot(&mut bbo_buf, 7, now_ms * 1_000_000, 100.0, 100.1);
        write_bbo_slot(&mut bbo_buf, 10, now_ms * 1_000_000, 100.2, 100.3);
        fs::write(&bbo_path, &bbo_buf).unwrap();

        let depth_total = version_hdr + NUM_SYMBOLS * NUM_EXCHANGES * 256;
        let mut depth_buf = vec![0_u8; depth_total];
        depth_buf[version_hdr + 184..version_hdr + 200].copy_from_slice(&DEPTH_MAGIC_V12);
        let d_off = version_hdr + 10 * 256;
        depth_buf[d_off..d_off + 4].copy_from_slice(&2_u32.to_le_bytes());
        depth_buf[d_off + 4] = 10;
        depth_buf[d_off + 6..d_off + 8].copy_from_slice(&0_u16.to_le_bytes());
        depth_buf[d_off + 16..d_off + 24].copy_from_slice(&(now_ms * 1_000_000).to_le_bytes());
        // Write 2 bid levels and 2 ask levels for TradeXYZ depth enrichment.
        for (i, (px, sz)) in [(100.2_f64, 5.0_f64), (100.1_f64, 10.0_f64)]
            .into_iter()
            .enumerate()
        {
            let p_off = d_off + 24 + i * 16;
            depth_buf[p_off..p_off + 8].copy_from_slice(&px.to_le_bytes());
            depth_buf[p_off + 8..p_off + 16].copy_from_slice(&sz.to_le_bytes());
        }
        for (i, (px, sz)) in [(100.3_f64, 4.0_f64), (100.4_f64, 8.0_f64)]
            .into_iter()
            .enumerate()
        {
            let p_off = d_off + 104 + i * 16;
            depth_buf[p_off..p_off + 8].copy_from_slice(&px.to_le_bytes());
            depth_buf[p_off + 8..p_off + 16].copy_from_slice(&sz.to_le_bytes());
        }
        fs::write(&depth_path, &depth_buf).unwrap();

        let mut cfg: ArcusXyzBasisConfig =
            toml::from_str(include_str!("../../config.arcus_xyz_basis.example.toml")).unwrap();
        cfg.shm_book_feed.enabled = true;
        cfg.shm_book_feed.bbo_shm_path = bbo_path.display().to_string();
        cfg.shm_book_feed.depth_shm_path = depth_path.display().to_string();

        let mut feed = ShmBookFeed::try_open(&cfg).expect("SHM feed should open");
        // Matrix V12 stores venue source timestamps only without an independent feeder receipt
        // clock (`feeder_receipt_ms: None`), so ShmBookFeed MUST fail closed and fall back to REST.
        assert!(feed.read_books(&cfg, now_ms).is_none());

        let (mut arc_norm, mut hl_norm) = feed.inner.read_pair().expect("raw V12 slots decode");
        assert!(arc_norm.feeder_receipt_ms.is_none());
        assert!(hl_norm.feeder_receipt_ms.is_none());

        // When an independent feeder local receipt timestamp IS supplied, fresh frames pass
        // (including positive venue source clock lead <= max_venue_clock_skew_ms).
        arc_norm.feeder_receipt_ms = Some(now_ms);
        hl_norm.feeder_receipt_ms = Some(now_ms);
        let (arc, hl, rx_ms) = convert_normalized_shm_pair(
            &cfg,
            &cfg.hl_coin,
            now_ms,
            arc_norm.clone(),
            hl_norm.clone(),
        )
        .expect("explicit independent feeder receipt clock should decode");
        assert_eq!(rx_ms, now_ms);
        assert_eq!(arc.bid_px, Decimal::from(100));
        assert_eq!(hl.bids.len(), 2);
        assert_eq!(hl.asks.len(), 2);

        let mut arc_skew = arc_norm.clone();
        let mut hl_skew = hl_norm.clone();
        arc_skew.source_ms = now_ms + 50;
        hl_skew.source_ms = now_ms + 50;
        arc_skew.feeder_receipt_ms = Some(now_ms);
        hl_skew.feeder_receipt_ms = Some(now_ms);
        let (arc_s, hl_s, rx_s) =
            convert_normalized_shm_pair(&cfg, &cfg.hl_coin, now_ms, arc_skew, hl_skew)
                .expect("small positive venue source lead should decode with true rx_ms");
        assert_eq!(rx_s, now_ms);
        assert_eq!(arc_s.source_ms, now_ms + 50);
        assert_eq!(hl_s.bbo.timestamp_ms, now_ms + 50);

        // #677 counterexample: venue source clock +600 ms ahead while local feeder receipt is
        // 500 ms stale MUST fail against the 250 ms receipt TTL (never masked by source_ms).
        let mut arc_677 = arc_norm;
        let mut hl_677 = hl_norm;
        arc_677.source_ms = now_ms + 600;
        hl_677.source_ms = now_ms + 600;
        arc_677.feeder_receipt_ms = Some(now_ms);
        hl_677.feeder_receipt_ms = Some(now_ms);
        assert!(
            convert_normalized_shm_pair(&cfg, &cfg.hl_coin, now_ms + 500, arc_677, hl_677)
                .is_none()
        );
    }

    #[test]
    fn adl_delta_emergency_blocks_new_entries_and_permits_reduce_only_exits() {
        let adl_emergency = AdlDeltaAction::EmergencyReduceLeg {
            leg: aleph_tx::strategy::tail_risk::PairedLeg::Primary,
            is_buy: false,
            qty_base: 2.0,
            reduce_only: true,
            elapsed_ms: 40,
            within_response_sla: true,
        };
        let adl_balanced = AdlDeltaAction::Balanced {
            net_delta_base: 0.0,
            delta_ratio: 0.0,
        };
        let entry = BasisAction::EnterPairIoc {
            direction_arcus_buy: true,
            qty: Decimal::ONE,
            arcus_limit_px: Decimal::from(100),
            xyz_limit_px: Decimal::from(100),
            raw_edge_bp: 12.0,
            req_edge_bp: 10.0,
            brake_scale: 1.0,
        };
        let exit = BasisAction::ExitPairIoc {
            direction_arcus_buy: false,
            qty: Decimal::ONE,
            arcus_limit_px: Decimal::from(100),
            xyz_limit_px: Decimal::from(100),
            timed_out: false,
        };
        let hedge_residual = BasisAction::HedgeResidualXyz {
            is_buy: false,
            qty: Decimal::ONE,
            limit_price: Decimal::from(100),
            reduce_only: true,
        };

        let hedge_residual_non_reduce = BasisAction::HedgeResidualXyz {
            is_buy: false,
            qty: Decimal::ONE,
            limit_price: Decimal::from(100),
            reduce_only: false,
        };

        assert!(adl_delta_blocks_action(&entry, &adl_emergency));
        assert!(!adl_delta_blocks_action(&exit, &adl_emergency));
        // A reduce-only residual hedge is risk-reducing and stays permitted.
        assert!(!adl_delta_blocks_action(&hedge_residual, &adl_emergency));
        // A NON-reduce-only residual hedge would grow gross on the ADL-trimmed leg -> blocked.
        assert!(adl_delta_blocks_action(
            &hedge_residual_non_reduce,
            &adl_emergency
        ));
        // With no active emergency, nothing is blocked by this predicate.
        assert!(!adl_delta_blocks_action(&entry, &adl_balanced));
        assert!(!adl_delta_blocks_action(
            &hedge_residual_non_reduce,
            &adl_balanced
        ));
    }

    #[test]
    fn oracle_gate_blocks_missing_or_divergent_new_entries_while_permitting_reduce_only_paths() {
        let entry = BasisAction::EnterPairIoc {
            direction_arcus_buy: true,
            qty: Decimal::ONE,
            arcus_limit_px: Decimal::from(100),
            xyz_limit_px: Decimal::from(100),
            raw_edge_bp: 12.0,
            req_edge_bp: 10.0,
            brake_scale: 1.0,
        };
        let exit = BasisAction::ExitPairIoc {
            direction_arcus_buy: false,
            qty: Decimal::ONE,
            arcus_limit_px: Decimal::from(100),
            xyz_limit_px: Decimal::from(100),
            timed_out: false,
        };
        let hedge_residual = BasisAction::HedgeResidualXyz {
            is_buy: false,
            qty: Decimal::ONE,
            limit_price: Decimal::from(100),
            reduce_only: true,
        };
        let hold = BasisAction::Hold { reason: "idle" };
        let max_div = 25.0;
        // Fresh oracle (age 0) for all divergence/missing/invalid assertions below; staleness is
        // exercised separately at the end of this test.
        let fresh = OracleFreshness {
            source_ms: 1_000,
            now_ms: 1_000,
            max_age_ms: 2_000,
            max_future_skew_ms: 5_000,
        };

        // #679 runtime catalog missing target coin -> None must fail closed on new entries.
        assert_eq!(
            evaluate_action_oracle_gate(&entry, Decimal::from(100), None, max_div, fresh),
            OracleGateOutcome::BlockEntryMissingOracle
        );

        // Exact 25.0 bp threshold is allowed; >25.0 bp is blocked on new entries.
        assert_eq!(
            evaluate_action_oracle_gate(
                &entry,
                "100.25".parse().unwrap(),
                Some(Decimal::from(100)),
                max_div,
                fresh,
            ),
            OracleGateOutcome::Allow
        );
        assert!(matches!(
            evaluate_action_oracle_gate(
                &entry,
                "100.25001".parse().unwrap(),
                Some(Decimal::from(100)),
                max_div,
                fresh,
            ),
            OracleGateOutcome::BlockEntryDiverged { divergence_bps } if divergence_bps > max_div
        ));

        // Non-positive oracle price fails cleanly as InvalidOracle.
        assert!(matches!(
            evaluate_action_oracle_gate(
                &entry,
                Decimal::from(100),
                Some(Decimal::ZERO),
                max_div,
                fresh
            ),
            OracleGateOutcome::InvalidOracle { .. }
        ));

        // Pre-dispatch refresh transition: initial Some(100.00) passes, then refreshed None or
        // diverged Some(99.60) is caught by the same pre-dispatch gate before dispatch.
        assert_eq!(
            evaluate_action_oracle_gate(
                &entry,
                Decimal::from(100),
                Some(Decimal::from(100)),
                max_div,
                fresh,
            ),
            OracleGateOutcome::Allow
        );
        assert_eq!(
            evaluate_action_oracle_gate(&entry, Decimal::from(100), None, max_div, fresh),
            OracleGateOutcome::BlockEntryMissingOracle
        );
        assert!(matches!(
            evaluate_action_oracle_gate(
                &entry,
                Decimal::from(100),
                Some("99.60".parse().unwrap()),
                max_div,
                fresh,
            ),
            OracleGateOutcome::BlockEntryDiverged { divergence_bps } if divergence_bps > max_div
        ));

        // Stale oracle fails closed for NEW entries even when the price looks perfectly aligned
        // (zero divergence), and the age is reported.
        let stale = OracleFreshness {
            source_ms: 1_000,
            now_ms: 1_000 + 2_001,
            max_age_ms: 2_000,
            max_future_skew_ms: 5_000,
        };
        assert!(matches!(
            evaluate_action_oracle_gate(
                &entry,
                Decimal::from(100),
                Some(Decimal::from(100)),
                max_div,
                stale,
            ),
            OracleGateOutcome::BlockEntryStaleOracle { age_ms } if age_ms == 2_001
        ));
        // But a stale oracle does NOT block risk-reducing exits/hedges or Hold.
        assert_eq!(
            evaluate_action_oracle_gate(
                &exit,
                Decimal::from(100),
                Some(Decimal::from(100)),
                max_div,
                stale
            ),
            OracleGateOutcome::Allow
        );
        assert_eq!(
            evaluate_action_oracle_gate(
                &hedge_residual,
                Decimal::from(100),
                Some(Decimal::from(100)),
                max_div,
                stale
            ),
            OracleGateOutcome::Allow
        );

        // Zero timestamps and future-skewed oracle source clocks fail closed for NEW entries,
        // while bounded skew within `max_future_skew_ms` and reduce-only exits stay allowed.
        let zero_clock = OracleFreshness {
            source_ms: 0,
            now_ms: 0,
            max_age_ms: 2_000,
            max_future_skew_ms: 5_000,
        };
        assert!(matches!(
            evaluate_action_oracle_gate(
                &entry,
                Decimal::from(100),
                Some(Decimal::from(100)),
                max_div,
                zero_clock,
            ),
            OracleGateOutcome::BlockEntryStaleOracle { .. }
        ));
        assert_eq!(
            evaluate_action_oracle_gate(
                &exit,
                Decimal::from(100),
                Some(Decimal::from(100)),
                max_div,
                zero_clock,
            ),
            OracleGateOutcome::Allow
        );

        let future_skewed = OracleFreshness {
            source_ms: 1_000 + 5_001,
            now_ms: 1_000,
            max_age_ms: 2_000,
            max_future_skew_ms: 5_000,
        };
        assert!(matches!(
            evaluate_action_oracle_gate(
                &entry,
                Decimal::from(100),
                Some(Decimal::from(100)),
                max_div,
                future_skewed,
            ),
            OracleGateOutcome::BlockEntryStaleOracle { .. }
        ));
        assert_eq!(
            evaluate_action_oracle_gate(
                &exit,
                Decimal::from(100),
                Some(Decimal::from(100)),
                max_div,
                future_skewed,
            ),
            OracleGateOutcome::Allow
        );

        let bounded_skew = OracleFreshness {
            source_ms: 1_000 + 5_000,
            now_ms: 1_000,
            max_age_ms: 2_000,
            max_future_skew_ms: 5_000,
        };
        assert_eq!(
            evaluate_action_oracle_gate(
                &entry,
                Decimal::from(100),
                Some(Decimal::from(100)),
                max_div,
                bounded_skew,
            ),
            OracleGateOutcome::Allow
        );

        // Reduce-only exits/hedges and Hold stay permitted even with missing or 100 bp diverged oracle.
        for oracle_px in [None, Some(Decimal::from(99))] {
            assert_eq!(
                evaluate_action_oracle_gate(&exit, Decimal::from(100), oracle_px, max_div, fresh),
                OracleGateOutcome::Allow
            );
            assert_eq!(
                evaluate_action_oracle_gate(
                    &hedge_residual,
                    Decimal::from(100),
                    oracle_px,
                    max_div,
                    fresh
                ),
                OracleGateOutcome::Allow
            );
            assert_eq!(
                evaluate_action_oracle_gate(&hold, Decimal::from(100), oracle_px, max_div, fresh),
                OracleGateOutcome::Allow
            );
        }
    }

    #[test]
    fn wp1c_runtime_hl_market_policy_revalidates_growth_mode_fee_scale_and_delisting() {
        let cfg: ArcusXyzBasisConfig =
            toml::from_str(include_str!("../../config.arcus_xyz_basis.example.toml")).unwrap();
        let make_market =
            |growth_mode: Option<&str>, is_delisted: bool, fee_scale: Option<&str>| PerpMarket {
                asset_id: 110_000,
                asset: hyperliquid::PerpAsset {
                    name: cfg.hl_coin.clone(),
                    sz_decimals: 2,
                    max_leverage: 10,
                    is_delisted,
                    growth_mode: growth_mode.map(str::to_owned),
                    deployer_fee_scale: fee_scale.map(str::to_owned),
                },
                collateral_token: Some(0),
                mark_price: Decimal::from(100),
                oracle_price: Decimal::from(100),
                hourly_funding: Decimal::ZERO,
                open_interest: Decimal::from(1000),
            };

        assert_eq!(
            evaluate_runtime_hl_market_policy(
                Some(&make_market(Some("enabled"), false, Some("1.0"))),
                &cfg
            ),
            RuntimeHlMarketStatus::Normal
        );
        // Growth mode disabled at runtime -> ReduceOnly (blocks new entries, allows exits).
        assert!(matches!(
            evaluate_runtime_hl_market_policy(
                Some(&make_market(Some("disabled"), false, Some("1.0"))),
                &cfg
            ),
            RuntimeHlMarketStatus::ReduceOnly { .. }
        ));
        // Deployer fee scale raised above max_hl_deployer_fee_scale -> ReduceOnly.
        assert!(matches!(
            evaluate_runtime_hl_market_policy(
                Some(&make_market(Some("enabled"), false, Some("2.0"))),
                &cfg
            ),
            RuntimeHlMarketStatus::ReduceOnly { .. }
        ));
        // Delisted at runtime -> HaltAndFlatten.
        assert!(matches!(
            evaluate_runtime_hl_market_policy(
                Some(&make_market(Some("enabled"), true, Some("1.0"))),
                &cfg
            ),
            RuntimeHlMarketStatus::HaltAndFlatten { .. }
        ));
        // Missing market metadata -> ReduceOnly.
        assert!(matches!(
            evaluate_runtime_hl_market_policy(None, &cfg),
            RuntimeHlMarketStatus::ReduceOnly { .. }
        ));

        // Intent classification covers EmergencyReduceArcus and HaltAndFlatten cleanly.
        assert_eq!(
            classify_intent(&BasisAction::EmergencyReduceArcus {
                is_buy: false,
                qty: Decimal::ONE,
                limit_price: Decimal::from(100),
                reduce_only: true,
            }),
            Some(OrderIntentClass::EmergencyHedge)
        );
        assert_eq!(
            classify_intent(&BasisAction::HaltAndFlatten {
                net_delta_base: 1.0,
                elapsed_ms: 250,
                reason: "adl".into(),
            }),
            None
        );
    }

    async fn spawn_mock_venue(
        status_codes: Vec<(u16, &'static str)>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}/order");
        let handle = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (code, body) in status_codes {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    requests.push(String::from_utf8_lossy(&buf[..n]).into_owned());
                    let status_text = match code {
                        200 => "OK",
                        429 => "Too Many Requests",
                        _ => "Bad Request",
                    };
                    let resp = format!(
                        "HTTP/1.1 {code} {status_text}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
            requests
        });
        (url, handle)
    }

    #[test]
    fn wp3_shadow_runner_persists_daily_loss_enforces_lease_simulates_fills_and_reconciles() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir_all(&root).unwrap();
        let mut cfg: ArcusXyzBasisConfig =
            toml::from_str(include_str!("../../config.arcus_xyz_basis.example.toml")).unwrap();
        cfg.daily_loss_state_path = root.join("shadow-daily-loss.json");
        cfg.persist_ms = 0;
        cfg.entry_bp = 8.0;
        cfg.exit_bp = 0.0;
        cfg.require_arcus_cancel_lease = true;
        cfg.account_refresh_interval_ms = 500;
        let mut shadow =
            ShadowRunnerState::open_with_constraints(cfg.clone(), VenueOrderConstraints::default())
                .unwrap();

        let arc = ArcusBookSnapshot {
            source_ms: 10_000,
            receipt_ms: 10_000,
            bid_px: Decimal::new(9995, 2),
            bid_sz: Decimal::from(5),
            ask_px: Decimal::new(9996, 2),
            ask_sz: Decimal::from(5),
        };
        let hl = hyperliquid::ValidatedBook {
            bbo: hyperliquid::BestBidAsk {
                coin: "xyz:ANT".into(),
                timestamp_ms: 10_000,
                bid: Decimal::new(10012, 2),
                bid_size: Decimal::from(5),
                ask: Decimal::new(10014, 2),
                ask_size: Decimal::from(5),
            },
            bids: vec![(Decimal::new(10012, 2), Decimal::from(5))],
            asks: vec![(Decimal::new(10014, 2), Decimal::from(5))],
        };
        // No hardcoded cancel_lease_ok=true: unverified lease blocks opening when required.
        let blocked = shadow
            .step(10_000, 10_000, 10_000, &arc, &hl, false)
            .unwrap();
        assert!(matches!(
            blocked,
            BasisAction::Hold {
                reason: "arcus_cancel_lease_required"
            }
        ));

        // Verified lease executes simulated fill and debits 4-leg fee into persisted daily_loss.
        let entered = shadow
            .step(10_100, 10_100, 10_100, &arc, &hl, true)
            .unwrap();
        assert!(
            matches!(entered, BasisAction::EnterPairIoc { .. }),
            "{entered:?}"
        );
        assert_eq!(shadow.simulated_fills, 1);
        assert!(shadow.sim_inv_arc > Decimal::ZERO);
        assert!(!cfg.daily_loss_state_path.exists());
        let shadow_dl = shadow_daily_loss_state_path(&cfg.daily_loss_state_path);
        assert!(shadow_dl.exists());
        assert!(append_path_suffix(&shadow_dl, ".lock").exists());

        // Periodic read-only live reconciliation detects position drift cleanly.
        let drift = shadow.reconcile_live_positions_readonly(10_700, Decimal::ZERO, Decimal::ZERO);
        assert!(drift.is_some());
        assert_eq!(shadow.reconcile_drifts, 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn wp3_mock_exchange_stress_single_leg_failure_and_halt_recovery() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir_all(&root).unwrap();
        let halt_path = root.join("halt-state.json");
        let cap_path = root.join("hard-cap.json");
        fs::write(
            &cap_path,
            r#"{"max_order_usd":500.0,"max_position_usd":2000.0,"max_total_notional_usd":2000.0,"max_daily_loss_pct":0.05,"equity_weight":1.0}"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&cap_path, fs::Permissions::from_mode(0o444)).unwrap();
        }
        let mut cfg: ArcusXyzBasisConfig =
            toml::from_str(include_str!("../../config.arcus_xyz_basis.example.toml")).unwrap();
        cfg.daily_loss_state_path = root.join("dl.json");
        cfg.halt_state_path = Some(halt_path.clone());
        cfg.hard_cap_file_path = Some(cap_path.clone());
        cfg.persist_ms = 0;
        cfg.scan_gates_enabled = true;
        cfg.scan_gates.known_clock_offset_upper_ms = 50;
        let _cap = HardCapPolicy::load_readonly(&cap_path).unwrap();
        let mut engine = ArcusXyzBasisEngine::new(cfg.clone()).unwrap();
        let mut halt_gate = PersistentHaltGate::open(cfg.halt_state_path.clone()).unwrap();

        // Mock Scenario 1: Leg-1 (Arcus) fills 200 OK, Leg-2 (HL) fails 400 -> oneleg adverse abort + flatten on Arcus + 2nd miss triggers 300s pause!
        let (arc_url, arc_req_task) = spawn_mock_venue(vec![
            (200, r#"{"filled":true,"avg_px":"100.00"}"#),
            (200, r#"{"flattened":true,"avg_px":"99.90"}"#),
        ])
        .await;
        let (hl_url, hl_req_task) = spawn_mock_venue(vec![
            (400, r#"{"error":"ioc_no_fill"}"#),
            (429, r#"{"error":"429 too many requests"}"#),
        ])
        .await;

        let client = reqwest::Client::new();
        let (r1, r2) = tokio::join!(
            client
                .post(&arc_url)
                .json(&json!({"leg":"arc","side":"buy","qty":"1.0"}))
                .send(),
            client
                .post(&hl_url)
                .json(&json!({"leg":"hl","side":"sell","qty":"1.0"}))
                .send(),
        );
        assert_eq!(r1.unwrap().status().as_u16(), 200);
        assert_eq!(r2.unwrap().status().as_u16(), 400);

        // Adverse move on Arcus (100.00 -> 99.90 = 10 bp > 8 bp) triggers AbortAndFlattenFirstLeg
        let rec = evaluate_oneleg_recovery(
            &cfg.oneleg_recovery,
            &OneLegRecoveryInput {
                first_leg_venue: BasisVenue::Arcus,
                first_leg_is_buy: true,
                first_leg_fill_px: Decimal::from(100),
                first_leg_current_bid: Decimal::new(9990, 2),
                first_leg_current_ask: Decimal::new(9992, 2),
                hedge_venue_touch_px: Decimal::new(10008, 2),
                roundtrip_fee_bps: cfg.total_roundtrip_fee_bps(),
                elapsed_ms: 150,
            },
        );
        let flatten_px = match rec {
            OneLegRecoveryDecision::AbortAndFlattenFirstLeg {
                flatten_limit_px, ..
            } => flatten_limit_px,
            other => panic!("expected AbortAndFlattenFirstLeg, got {other:?}"),
        };
        let flat_resp = client
            .post(&arc_url)
            .json(&json!({"leg":"arc","side":"sell","reduce_only":true,"limit_px":flatten_px.to_string()}))
            .send()
            .await
            .unwrap();
        assert_eq!(flat_resp.status().as_u16(), 200);
        let shortfall = OrphanImplementationShortfall::compute(
            "mock-orphan-1",
            BasisVenue::Arcus,
            BasisVenue::Arcus,
            true,
            Decimal::ONE,
            Decimal::from(100),
            Decimal::from(100),
            Decimal::new(10008, 2),
            Decimal::new(9990, 2),
            cfg.entry_bp,
            cfg.arcus_entry_fee_bps + cfg.arcus_exit_fee_bps,
            OrphanOutcome::AbortedAndFlattened,
        );
        assert!(shortfall.total_shortfall_bps > 10.0);

        // Two misses within 5 min activate 300s asymmetric open pause while keeping exits active.
        engine.record_hedge_miss(100_000);
        engine.record_hedge_miss(120_000);
        let guard = DailyLossGuard::open(None, 0.05, 1_000.0, 1).unwrap();
        let arc_snap = ArcusBookSnapshot {
            source_ms: 120_050,
            receipt_ms: 120_050,
            bid_px: Decimal::new(9990, 2),
            bid_sz: Decimal::from(5),
            ask_px: Decimal::new(9991, 2),
            ask_sz: Decimal::from(5),
        };
        let hl_snap = hyperliquid::ValidatedBook {
            bbo: hyperliquid::BestBidAsk {
                coin: "xyz:ANT".into(),
                timestamp_ms: 120_050,
                bid: Decimal::new(10020, 2),
                bid_size: Decimal::from(5),
                ask: Decimal::new(10022, 2),
                ask_size: Decimal::from(5),
            },
            bids: vec![(Decimal::new(10020, 2), Decimal::from(5))],
            asks: vec![(Decimal::new(10022, 2), Decimal::from(5))],
        };
        let paused = engine.on_books(120_060, &arc_snap, &hl_snap, 120_050, &guard, true);
        assert!(matches!(
            paused,
            BasisAction::Hold {
                reason: "scan_gate_asymmetric_open_pause"
            }
        ));

        // Mock Scenario 2: 429 rate-limit response -> AutoResumeTransient resumes after backoff;
        // daily-loss limit breach -> ManualUnlockRequired persists sticky halt across restart.
        let r_429 = client
            .post(&hl_url)
            .json(&json!({"probe":true}))
            .send()
            .await
            .unwrap();
        assert_eq!(r_429.status().as_u16(), 429);
        halt_gate
            .record_halt(
                200_000,
                PersistentHaltGate::classify_error("429 Too Many Requests"),
            )
            .unwrap();
        assert!(halt_gate.can_resume(201_000).is_err());
        assert!(halt_gate.can_resume(206_000).is_ok());

        halt_gate
            .record_halt(
                210_000,
                PersistentHaltGate::classify_error("daily_loss_limit_breached"),
            )
            .unwrap();
        let mut restarted_gate = PersistentHaltGate::open(Some(halt_path.clone())).unwrap();
        assert!(restarted_gate.can_resume(999_999_999).is_err());
        restarted_gate
            .manual_unlock(1_000_000_000, "test unlock")
            .unwrap();
        assert!(restarted_gate.can_resume(999_999_999).is_ok());

        assert_eq!(arc_req_task.await.unwrap().len(), 2);
        assert_eq!(hl_req_task.await.unwrap().len(), 2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&cap_path, fs::Permissions::from_mode(0o644));
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn wp3_gap1_shadow_readonly_reconciliation_handles_unconfigured_offline_and_drift() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir_all(&root).unwrap();
        let mut cfg: ArcusXyzBasisConfig =
            toml::from_str(include_str!("../../config.arcus_xyz_basis.example.toml")).unwrap();
        cfg.daily_loss_state_path = root.join("shadow-gap1-dl.json");
        cfg.account_refresh_interval_ms = 500;

        // Read-only env lookup parses public account identifiers without private signing keys.
        let ro_env = root.join("readonly.env");
        fs::write(
            &ro_env,
            "ARCUS_ACCOUNT_ADDRESS=0x1111111111111111111111111111111111111111\nARCUS_ACCOUNT_INDEX=2\nHYPERLIQUID_ACCOUNT_ADDRESS=0x2222222222222222222222222222222222222222\n",
        )
        .unwrap();
        let parsed = resolve_shadow_readonly_accounts(Some(&ro_env))
            .unwrap()
            .expect("should resolve readonly accounts without private keys");
        assert_eq!(
            parsed.hl_account,
            "0x2222222222222222222222222222222222222222"
        );

        let mut shadow =
            ShadowRunnerState::open_with_constraints(cfg, VenueOrderConstraints::default())
                .unwrap();
        shadow.sim_inv_arc = Decimal::ONE;
        shadow.sim_inv_xyz = -Decimal::ONE;

        // Unconfigured fallback returns explicit Unconfigured outcome gracefully.
        assert!(matches!(
            reconcile_shadow_positions_from_readings(&mut shadow, 1_000, None),
            ShadowLivePollOutcome::Unconfigured
        ));
        // Offline endpoint falls back gracefully without failing shadow execution.
        assert!(matches!(
            reconcile_shadow_positions_from_readings(
                &mut shadow,
                1_600,
                Some(Err("network_timeout".to_string()))
            ),
            ShadowLivePollOutcome::Offline { .. }
        ));
        // Live match returns ReconciledOk; divergence increments drift counter.
        assert!(matches!(
            reconcile_shadow_positions_from_readings(
                &mut shadow,
                2_200,
                Some(Ok((Decimal::ONE, -Decimal::ONE)))
            ),
            ShadowLivePollOutcome::ReconciledOk { .. }
        ));
        assert!(matches!(
            reconcile_shadow_positions_from_readings(
                &mut shadow,
                2_800,
                Some(Ok((Decimal::ZERO, Decimal::ZERO)))
            ),
            ShadowLivePollOutcome::DriftDetected(_)
        ));
        assert_eq!(shadow.reconcile_drifts, 1);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn wp3_gap2_dynamic_max_notional_enforced_as_open_cap() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir_all(&root).unwrap();
        let mut cfg: ArcusXyzBasisConfig =
            toml::from_str(include_str!("../../config.arcus_xyz_basis.example.toml")).unwrap();
        cfg.daily_loss_state_path = root.join("shadow-gap2-dl.json");
        cfg.persist_ms = 0;
        cfg.clip_usd = 500.0;
        cfg.max_notional_usd = 2_000.0;
        cfg.equity_weight = 0.5;
        cfg.equity_buffer_arcus_usd = 100.0;
        cfg.equity_buffer_hl_usd = 100.0;
        cfg.leverage = 1.0;

        let mut engine = ArcusXyzBasisEngine::new(cfg.clone()).unwrap();
        engine.set_constraints(VenueOrderConstraints {
            arcus_step_size: Decimal::new(1, 1),
            arcus_min_order_size: Decimal::new(1, 1),
            arcus_min_order_notional_usd: 5.0,
            hl_sz_decimals: 1,
            hl_min_order_notional_usd: 10.0,
        });
        // min(500 - 100, 400 - 100) * 0.5 * 1.0 = $150 dynamic max notional!
        let cap = update_dynamic_equity_cap(&mut engine, &cfg, 500.0, 400.0);
        assert!((cap - 150.0).abs() < 1e-9);

        let guard = DailyLossGuard::open(None, 0.05, 1_000.0, 1).unwrap();
        let arc = ArcusBookSnapshot {
            source_ms: 10_000,
            receipt_ms: 10_000,
            bid_px: Decimal::new(9989, 2),
            bid_sz: Decimal::from(10),
            ask_px: Decimal::new(9990, 2),
            ask_sz: Decimal::from(10),
        };
        let hl = hyperliquid::ValidatedBook {
            bbo: hyperliquid::BestBidAsk {
                coin: "xyz:ANT".into(),
                timestamp_ms: 10_000,
                bid: Decimal::new(10010, 2),
                bid_size: Decimal::from(10),
                ask: Decimal::new(10011, 2),
                ask_size: Decimal::from(10),
            },
            bids: vec![(Decimal::new(10010, 2), Decimal::from(10))],
            asks: vec![(Decimal::new(10011, 2), Decimal::from(10))],
        };
        match engine.on_books(10_000, &arc, &hl, 10_000, &guard, true) {
            BasisAction::EnterPairIoc {
                qty,
                arcus_limit_px,
                xyz_limit_px,
                ..
            } => {
                let ref_px = arcus_limit_px.max(xyz_limit_px).to_f64().unwrap();
                assert!(qty > Decimal::ZERO);
                assert!(qty.to_f64().unwrap() * ref_px <= 150.0 + 1e-6);
            }
            other => panic!("expected capped EnterPairIoc, got {other:?}"),
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn wp3_gap3_daily_loss_hard_cap_and_mtm_breaches_persist_sticky_halt() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir_all(&root).unwrap();

        // Case A: hard-cap file violation writes sticky manual-unlock halt.
        let cap_path = root.join("hard-cap-a.json");
        fs::write(
            &cap_path,
            r#"{"max_order_usd":10.0,"max_position_usd":100.0,"max_total_notional_usd":100.0,"max_daily_loss_pct":0.02,"equity_weight":1.0}"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&cap_path, fs::Permissions::from_mode(0o444)).unwrap();
        }
        let halt_cap = root.join("halt-cap.json");
        let mut cfg: ArcusXyzBasisConfig =
            toml::from_str(include_str!("../../config.arcus_xyz_basis.example.toml")).unwrap();
        cfg.hard_cap_file_path = Some(cap_path.clone());
        cfg.halt_state_path = Some(halt_cap.clone());
        cfg.canary_max_order_usd = 100.0; // exceeds hard cap 10.0 while remaining valid for example total notional
        let mut dl_a = DailyLossGuard::open(None, 0.05, 1_000.0, 1).unwrap();
        let mut gate_a = PersistentHaltGate::open(Some(halt_cap.clone())).unwrap();
        assert!(
            enforce_rts6_startup_gates(&cfg, &mut dl_a, &mut gate_a, 1_000.0, 1, 50_000).is_err()
        );
        let mut reopened_a = PersistentHaltGate::open(Some(halt_cap.clone())).unwrap();
        assert!(reopened_a.can_resume(999_999_999).is_err());
        reopened_a
            .manual_unlock(1_000_000_000, "test unlock")
            .unwrap();
        assert!(reopened_a.can_resume(999_999_999).is_ok());

        // Case B: daily-loss breach at startup writes sticky manual-unlock halt.
        let halt_dl = root.join("halt-dl.json");
        cfg.hard_cap_file_path = None;
        cfg.halt_state_path = Some(halt_dl.clone());
        let mut dl_b = DailyLossGuard::open(None, 0.05, 1_000.0, 1).unwrap();
        let mut gate_b = PersistentHaltGate::open(Some(halt_dl.clone())).unwrap();
        assert!(
            enforce_rts6_startup_gates(&cfg, &mut dl_b, &mut gate_b, 900.0, 1, 60_000).is_err()
        );
        let mut reopened_b = PersistentHaltGate::open(Some(halt_dl.clone())).unwrap();
        assert!(reopened_b.can_resume(999_999_999).is_err());

        // Case C: MTM stop loss breach (when opted in) writes sticky manual-unlock halt.
        let halt_mtm = root.join("halt-mtm.json");
        cfg.allocated_capital_usd = 1_000.0;
        cfg.max_mtm_equity_drawdown_pct = 0.03;
        cfg.halt_state_path = Some(halt_mtm.clone());
        let mut eng_c = ArcusXyzBasisEngine::new(cfg.clone()).unwrap();
        let mut gate_c = PersistentHaltGate::open(Some(halt_mtm.clone())).unwrap();
        assert!(!eng_c.update_mtm_equity(1_000.0));
        assert!(eng_c.update_mtm_equity(940.0));
        gate_c
            .record_sticky_breach(70_000, "mtm_equity_stop_loss")
            .unwrap();
        let mut reopened_c = PersistentHaltGate::open(Some(halt_mtm)).unwrap();
        assert!(reopened_c.can_resume(999_999_999).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&cap_path, fs::Permissions::from_mode(0o644));
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn shadow_daily_loss_isolation_and_default_halt_path_persist_across_restarts() {
        let root = std::env::temp_dir().join(format!(
            "arcus_xyz_shadow_halt_isolation_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let mut cfg: ArcusXyzBasisConfig =
            toml::from_str(include_str!("../../config.arcus_xyz_basis.example.toml")).unwrap();
        cfg.daily_loss_state_path = root.join("live-daily-loss.json");
        cfg.journal_path = root.join("live-journal.jsonl");
        cfg.halt_state_path = None;
        cfg.allocated_capital_usd = 1_000.0;

        // Shadow must isolate its daily-loss state & lock without creating or locking live paths.
        let shadow =
            ShadowRunnerState::open_with_constraints(cfg.clone(), VenueOrderConstraints::default())
                .unwrap();
        assert!(!cfg.daily_loss_state_path.exists());
        let live_lock_path = append_path_suffix(&cfg.daily_loss_state_path, ".lock");
        assert!(!live_lock_path.exists());
        let shadow_dl = shadow_daily_loss_state_path(&cfg.daily_loss_state_path);
        assert!(shadow_dl.exists());
        assert!(append_path_suffix(&shadow_dl, ".lock").exists());
        assert!(
            ShadowRunnerState::open_with_constraints(
                cfg.clone(),
                VenueOrderConstraints::default(),
            )
            .is_err()
        );
        let live_lock =
            aleph_tx::strategy::arcus_xyz_basis::lock_state_file(&live_lock_path).unwrap();
        drop(shadow);
        drop(live_lock);

        // When halt_state_path is None, canary derives a persistent sibling and stays halted on restart.
        let derived_halt = effective_halt_state_path(&cfg);
        assert_eq!(derived_halt, root.join("live-daily-loss.json.halt.json"));
        let mut dl =
            DailyLossGuard::open(Some(cfg.daily_loss_state_path.clone()), 0.05, 1_000.0, 1)
                .unwrap();
        let mut gate = PersistentHaltGate::open(Some(derived_halt.clone())).unwrap();
        assert!(enforce_rts6_startup_gates(&cfg, &mut dl, &mut gate, 900.0, 1, 60_000).is_err());
        assert!(derived_halt.exists());

        let mut reopened = PersistentHaltGate::open(Some(derived_halt)).unwrap();
        assert!(reopened.can_resume(999_999_999).is_err());
        reopened
            .manual_unlock(1_000_000_000, "test unlock")
            .unwrap();
        assert!(reopened.can_resume(999_999_999).is_ok());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn manual_unlock_cli_parses_and_clears_sticky_halt_across_restart() {
        let parsed = parse_command(&[
            "--manual-unlock".into(),
            "cfg.toml".into(),
            "--reason".into(),
            "operator checked positions".into(),
        ])
        .unwrap();
        assert_eq!(
            parsed,
            Command::ManualUnlock {
                config: PathBuf::from("cfg.toml"),
                reason: "operator checked positions".into(),
            }
        );
        assert!(parse_command(&["--manual-unlock".into(), "cfg.toml".into()]).is_err());
        assert!(
            parse_command(&[
                "--manual-unlock".into(),
                "cfg.toml".into(),
                "--reason".into(),
                "   ".into(),
            ])
            .is_err()
        );

        let root =
            std::env::temp_dir().join(format!("arcus_xyz_manual_unlock_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let mut cfg: ArcusXyzBasisConfig =
            toml::from_str(include_str!("../../config.arcus_xyz_basis.example.toml")).unwrap();
        cfg.daily_loss_state_path = root.join("daily-loss.json");
        cfg.journal_path = root.join("journal.jsonl");
        cfg.halt_state_path = None;
        let cfg_path = root.join("test.toml");
        fs::write(&cfg_path, toml::to_string(&cfg).unwrap()).unwrap();

        let halt_path = effective_halt_state_path(&cfg);
        let mut gate = PersistentHaltGate::open(Some(halt_path.clone())).unwrap();
        gate.record_sticky_breach(123_456, "tail_risk_halt: test")
            .unwrap();
        drop(gate);

        let mut blocked = PersistentHaltGate::open(Some(halt_path.clone())).unwrap();
        assert!(blocked.can_resume(999_999_999).is_err());
        drop(blocked);

        // Opted-in MTM stop persists its anchor and peak across a simulated restart.
        cfg.max_mtm_equity_drawdown_pct = 0.03;
        let mut store = MtmStopStore::open(&cfg);
        let mut eng1 = ArcusXyzBasisEngine::new(cfg.clone()).unwrap();
        assert!(!eng1.update_mtm_equity(1_000.0));
        assert!(!eng1.update_mtm_equity(1_010.0));
        persist_mtm_stop(&eng1, &mut store).unwrap();
        drop(eng1);
        let mut store2 = MtmStopStore::open(&cfg);
        let mut eng2 = ArcusXyzBasisEngine::new(cfg.clone()).unwrap();
        eng2.restore_mtm_stop(store2.load().unwrap().unwrap());
        // 1_010 * 0.97 = 979.7: a fresh anchor at 985 would not trip, the persisted peak does.
        assert!(!eng2.update_mtm_equity(985.0));
        assert!(eng2.update_mtm_equity(979.0));
        persist_mtm_stop(&eng2, &mut store2).unwrap();
        assert!(store2.load().unwrap().unwrap().breached);

        // A running canary holds the daily-loss lock, so unlock must refuse and leave the halt.
        let live_lock = aleph_tx::strategy::arcus_xyz_basis::lock_state_file(&append_path_suffix(
            &cfg.daily_loss_state_path,
            ".lock",
        ))
        .unwrap();
        let busy = run_manual_unlock(&cfg_path, "verified flat").unwrap_err();
        assert!(
            format!("{busy:#}").contains("live canary state lock"),
            "{busy:#}"
        );
        assert!(
            PersistentHaltGate::open(Some(halt_path.clone()))
                .unwrap()
                .can_resume(999_999_999)
                .is_err()
        );
        drop(live_lock);

        run_manual_unlock(&cfg_path, "verified flat").unwrap();

        let mut unlocked = PersistentHaltGate::open(Some(halt_path.clone())).unwrap();
        assert!(unlocked.can_resume(999_999_999).is_ok());
        let rec: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&halt_path).unwrap()).unwrap();
        assert_eq!(rec["unlocked"], true);
        assert_eq!(rec["reason"], "tail_risk_halt: test");
        assert_eq!(rec["halted_at_ms"], 123_456);
        assert_eq!(rec["unlock_reason"], "verified flat");
        assert!(rec["unlocked_at_ms"].as_i64().unwrap() > 0);
        // A repeated unlock has nothing to unlock and must keep the first audit record intact.
        run_manual_unlock(&cfg_path, "second unlock").unwrap();
        let rec_again: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&halt_path).unwrap()).unwrap();
        assert_eq!(rec_again, rec);
        // Unlock archives the MTM stop, so the next session re-anchors at its own equity.
        assert!(!MtmStopStore::path_for(&cfg).exists());
        assert!(MtmStopStore::open(&cfg).load().unwrap().is_none());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn run_check_passes_with_usdg_arcus_and_usdc_hyperliquid_policy() {
        run_check(Path::new("config.arcus_xyz_basis.example.toml")).unwrap();
    }

    #[tokio::test]
    async fn corporate_action_tracker_polls_arcus_endpoint_blocks_entries_and_triggers_flatten() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        // First poll returns empty list; second poll returns an upcoming split on ANT-USD;
        // third poll returns HTTP 500 to verify cached/static fallback vs fail_closed.
        let responses: Vec<(u16, String)> = vec![
            (200, r#"{"corporateActions":[]}"#.to_string()),
            (
                200,
                r#"{"corporateActions":[{"symbol":"ANT-USD","kind":"split","announcedAtMs":1796169600000,"exDate":"2026-12-03","status":"UPCOMING"}]}"#.to_string(),
            ),
            (500, r#"{"error":"upstream_down"}"#.to_string()),
        ];
        let server = tokio::spawn(async move {
            let mut paths = Vec::new();
            for (code, body) in responses {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let first_line = req.lines().next().unwrap_or_default().to_string();
                    paths.push(first_line);
                    let status_text = if code == 200 {
                        "OK"
                    } else {
                        "Internal Server Error"
                    };
                    let resp = format!(
                        "HTTP/1.1 {code} {status_text}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            }
            paths
        });

        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir_all(&root).unwrap();
        let mut cfg: ArcusXyzBasisConfig =
            toml::from_str(include_str!("../../config.arcus_xyz_basis.example.toml")).unwrap();
        cfg.daily_loss_state_path = root.join("corp-action-shadow-dl.json");
        cfg.persist_ms = 0;
        cfg.entry_bp = 8.0;
        cfg.exit_bp = 0.0;
        cfg.require_arcus_cancel_lease = false;
        cfg.arcus_entry_fee_bps = 0.0;
        cfg.arcus_exit_fee_bps = 0.0;
        cfg.hl_entry_fee_bps = 0.0;
        cfg.hl_exit_fee_bps = 0.0;
        cfg.corporate_actions.poll_interval_ms = 1_000;

        let mut shadow =
            ShadowRunnerState::open_with_constraints(cfg.clone(), VenueOrderConstraints::default())
                .unwrap();
        let mut tracker =
            CorporateActionTracker::new(corporate_action_http_client().unwrap(), base_url, &cfg);

        let t_before_announce = 1_796_169_500_000_i64; // 2026-12-01T23:58:20Z
        let initial = tracker
            .poll_once(&cfg, &mut shadow.engine, t_before_announce)
            .await
            .unwrap();
        assert!(initial.is_none());

        // Enter a valid position before any corporate action is active.
        let mk_arc = |ts: u64, bid: &str, ask: &str| ArcusBookSnapshot {
            source_ms: ts,
            receipt_ms: ts,
            bid_px: bid.parse().unwrap(),
            bid_sz: Decimal::from(5),
            ask_px: ask.parse().unwrap(),
            ask_sz: Decimal::from(5),
        };
        let mk_hl = |ts: u64, bid: &str, ask: &str| hyperliquid::ValidatedBook {
            bbo: hyperliquid::BestBidAsk {
                coin: "xyz:ANT".into(),
                timestamp_ms: ts,
                bid: bid.parse().unwrap(),
                bid_size: Decimal::from(5),
                ask: ask.parse().unwrap(),
                ask_size: Decimal::from(5),
            },
            bids: vec![(bid.parse().unwrap(), Decimal::from(5))],
            asks: vec![(ask.parse().unwrap(), Decimal::from(5))],
        };
        let t_enter = t_before_announce as u64;
        let enter = shadow
            .step(
                t_enter,
                t_enter,
                t_enter,
                &mk_arc(t_enter, "99.89", "99.90"),
                &mk_hl(t_enter, "100.10", "100.11"),
                true,
            )
            .unwrap();
        assert!(
            matches!(enter, BasisAction::EnterPairIoc { .. }),
            "{enter:?}"
        );
        assert!(shadow.sim_inv_arc > Decimal::ZERO);

        // Second poll (past poll_interval_ms) picks up the ANT-USD split from GET /v1/corporateActions.
        let t_after_announce = 1_796_169_605_000_i64; // 2026-12-02T00:00:05Z
        let active = tracker
            .refresh_if_due(&cfg, &mut shadow.engine, t_after_announce)
            .await
            .unwrap()
            .expect("active corporate action guard");
        assert_eq!(active.symbol, "ANT-USD");
        assert_eq!(active.action_kind, "split");
        let cutoff_ms = active.force_flat_at_ms as u64;

        // While flat or holding, new entries after announcement are blocked (reduce-only),
        // while open positions can still flatten at cutoff!
        let mut flat_cfg = cfg.clone();
        flat_cfg.daily_loss_state_path = root.join("corp-action-flat-shadow-dl.json");
        let mut flat_shadow =
            ShadowRunnerState::open_with_constraints(flat_cfg, VenueOrderConstraints::default())
                .unwrap();
        flat_shadow
            .engine
            .set_corporate_action(Some(active.clone()));
        let blocked_entry = flat_shadow
            .step(
                t_after_announce as u64,
                t_after_announce as u64,
                t_after_announce as u64,
                &mk_arc(t_after_announce as u64, "99.89", "99.90"),
                &mk_hl(t_after_announce as u64, "100.10", "100.11"),
                true,
            )
            .unwrap();
        assert_eq!(
            blocked_entry,
            BasisAction::Hold {
                reason: "corporate_action_open_halted"
            }
        );

        // At pre-cutoff force-flat timestamp, open position in `shadow` triggers HaltAndFlatten and flattens!
        let flatten = shadow
            .step(
                cutoff_ms,
                cutoff_ms,
                cutoff_ms,
                &mk_arc(cutoff_ms, "99.99", "100.00"),
                &mk_hl(cutoff_ms, "99.99", "100.00"),
                true,
            )
            .unwrap();
        assert!(
            matches!(
                flatten,
                BasisAction::HaltAndFlatten { ref reason, .. } if reason == "corporate_action_force_flat"
            ),
            "{flatten:?}"
        );
        assert_eq!(shadow.sim_inv_arc, Decimal::ZERO);
        assert_eq!(shadow.sim_inv_xyz, Decimal::ZERO);

        // Third poll fails with HTTP 500 -> returns Err, but preserves cached guard when fail_closed=false.
        let err = tracker
            .refresh_if_due(&cfg, &mut shadow.engine, t_after_announce + 5_000)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("500"));
        assert_eq!(shadow.engine.corporate_action(), Some(&active));

        let paths = server.await.unwrap();
        assert_eq!(paths.len(), 3);
        assert!(
            paths
                .iter()
                .all(|p| p.starts_with("GET /v1/corporateActions "))
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn wave2_multi_bucket_order_budget_with_shared_quota_backing_enforces_cross_process_limits() {
        let root = std::env::temp_dir().join(format!(
            "arcus_xyz_wave2_shared_quota_{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&root).unwrap();

        let mut cfg: ArcusXyzBasisConfig =
            toml::from_str(include_str!("../../config.arcus_xyz_basis.example.toml")).unwrap();
        cfg.order_budget.max_weight_per_window = 5;
        cfg.order_budget.entry_soft_cap_pct = 80; // soft_limit = 4
        cfg.shared_quota.arcus_ledger_path = Some(root.join("arcus_quota.bin"));
        cfg.shared_quota.hl_ledger_path = Some(root.join("hl_quota.bin"));
        cfg.shared_quota.capacity = Some(32);

        let mut budget_a = build_multi_bucket_order_budget(&cfg).unwrap();
        let mut budget_b = build_multi_bucket_order_budget(&cfg).unwrap();
        let pairs = [
            LinkedLimitWeightPair::unit("arcus"),
            LinkedLimitWeightPair::unit("hl"),
        ];

        // Process A consumes 4 units on Arcus+HL, reaching the soft cap across processes.
        for i in 0..4 {
            assert_eq!(
                admit_multi_bucket_intent(
                    &mut budget_a,
                    10_000 + i,
                    OrderIntentClass::RiskIncreasingEntry,
                    &pairs
                ),
                DualBudgetOutcome::Allow
            );
            budget_a.record_linked_dispatch(10_000 + i, &pairs);
        }

        // Process B immediately observes the shared soft-cap block for new entries, while exits/hedges stay allowed.
        assert!(matches!(
            admit_multi_bucket_intent(
                &mut budget_b,
                10_100,
                OrderIntentClass::RiskIncreasingEntry,
                &pairs
            ),
            DualBudgetOutcome::SkipEntry {
                venue: "arcus",
                decision: BudgetDecision::BlockedSoftCap {
                    used_weight: 4,
                    soft_limit: 4
                }
            }
        ));
        assert_eq!(
            admit_multi_bucket_intent(
                &mut budget_b,
                10_100,
                OrderIntentClass::ReduceOnlyExit,
                &pairs
            ),
            DualBudgetOutcome::Allow
        );
        assert_eq!(
            admit_multi_bucket_intent(
                &mut budget_b,
                10_100,
                OrderIntentClass::EmergencyHedge,
                &[LinkedLimitWeightPair::unit("hl")]
            ),
            DualBudgetOutcome::Allow
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn wave2_pretrade_risk_pipeline_blocks_entries_on_faults_while_exempting_exits_and_hedges() {
        let mut pipeline = PreTradeRiskPipeline::new(150.0).unwrap();
        let entry = BasisAction::EnterPairIoc {
            direction_arcus_buy: true,
            qty: Decimal::ONE,
            arcus_limit_px: Decimal::from(100),
            xyz_limit_px: Decimal::from(101),
            raw_edge_bp: 15.0,
            req_edge_bp: 10.0,
            brake_scale: 1.0,
        };
        let exit = BasisAction::ExitPairIoc {
            direction_arcus_buy: false,
            qty: Decimal::ONE,
            arcus_limit_px: Decimal::from(100),
            xyz_limit_px: Decimal::from(100),
            timed_out: false,
        };
        let hedge = BasisAction::HedgeResidualXyz {
            is_buy: false,
            qty: Decimal::ONE,
            limit_price: Decimal::from(100),
            reduce_only: true,
        };

        assert_eq!(
            evaluate_pretrade_risk_for_action(
                &mut pipeline,
                &entry,
                Decimal::ZERO,
                Decimal::ZERO,
                Duration::from_millis(100),
                false,
                true,
                true,
                false,
            ),
            RiskVerdict::Allowed
        );

        // Exposure cap exceeded (current 100 + new 101 = 201 > 150) blocks entry.
        assert_eq!(
            evaluate_pretrade_risk_for_action(
                &mut pipeline,
                &entry,
                Decimal::ONE,
                Decimal::from(-1),
                Duration::from_millis(200),
                false,
                true,
                true,
                false,
            ),
            RiskVerdict::Blocked(aleph_tx::execution::RiskBlockReason::ExposureCapExceeded)
        );

        // ReduceOnly defensive mode blocks entry, allows exit and emergency hedge.
        assert_eq!(
            evaluate_pretrade_risk_for_action(
                &mut pipeline,
                &entry,
                Decimal::ZERO,
                Decimal::ZERO,
                Duration::from_millis(300),
                false,
                true,
                true,
                true,
            ),
            RiskVerdict::Blocked(aleph_tx::execution::RiskBlockReason::DefensiveModeActive(
                DefensiveMode::ReduceOnly
            ))
        );
        assert_eq!(
            evaluate_pretrade_risk_for_action(
                &mut pipeline,
                &exit,
                Decimal::ONE,
                Decimal::from(-1),
                Duration::from_millis(310),
                true,
                false,
                false,
                true,
            ),
            RiskVerdict::Allowed
        );
        assert_eq!(
            evaluate_pretrade_risk_for_action(
                &mut pipeline,
                &hedge,
                Decimal::ONE,
                Decimal::ZERO,
                Duration::from_millis(320),
                true,
                false,
                false,
                true,
            ),
            RiskVerdict::Allowed
        );
    }

    #[test]
    fn wave2_cancel_lease_supervisor_lifecycle_renewal_fire_cap_and_clean_disarm() {
        let mut sup = CancelLeaseSupervisor::new(2).unwrap();
        sup.register_track(
            TrackLeaseRegistration {
                track_id: ARCUS_DMS_TRACK_ID.to_string(),
                venue_id: VenueId::ARCUS,
                account_index: 0,
                market_id: Some(7),
                policy: aleph_tx::strategy::arcus_xyz_basis::BasisDmsPreset::HighSafety.policy(),
            },
            20_000,
        )
        .unwrap();

        let t0 = Instant::now();
        assert!(!sup.allows_new_exposure(ARCUS_DMS_TRACK_ID, t0, 20_000));
        let deadline = sup
            .begin_renewal(ARCUS_DMS_TRACK_ID, 1_700_000_000_000_000_000, t0, 20_000)
            .unwrap();
        assert!(deadline > 1_700_000_000_000_000);
        sup.confirm_renewal(ARCUS_DMS_TRACK_ID, t0 + Duration::from_millis(20))
            .unwrap();
        assert!(sup.allows_new_exposure(
            ARCUS_DMS_TRACK_ID,
            t0 + Duration::from_millis(30),
            20_000
        ));
        // Clean shutdown fails until disarmed!
        assert!(sup.verify_clean_shutdown().is_err());

        sup.confirm_disarm(ARCUS_DMS_TRACK_ID, Some(7), "disarmed")
            .unwrap();
        assert!(sup.verify_clean_shutdown().is_ok());

        // Reaching max_daily_fires blocks further renewals on the same UTC day.
        sup.mark_reconciled(ARCUS_DMS_TRACK_ID).unwrap();
        assert_eq!(sup.record_dms_fire(ARCUS_DMS_TRACK_ID, 20_000).unwrap(), 1);
        sup.mark_reconciled(ARCUS_DMS_TRACK_ID).unwrap();
        assert_eq!(sup.record_dms_fire(ARCUS_DMS_TRACK_ID, 20_000).unwrap(), 2);
        assert_eq!(
            sup.status(ARCUS_DMS_TRACK_ID, t0, 20_000),
            Some(DmsTrackStatus::DailyFireLimitReached)
        );
        sup.mark_reconciled(ARCUS_DMS_TRACK_ID).unwrap();
        assert!(
            sup.begin_renewal(
                ARCUS_DMS_TRACK_ID,
                1_700_000_010_000_000_000,
                t0 + Duration::from_secs(10),
                20_000
            )
            .is_err()
        );
    }

    #[test]
    fn wave2_sequential_bounded_shadow_flow_and_is_telemetry() {
        let root = std::env::temp_dir().join(format!(
            "arcus_xyz_wave2_seq_shadow_{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&root).unwrap();

        let mut cfg: ArcusXyzBasisConfig =
            toml::from_str(include_str!("../../config.arcus_xyz_basis.example.toml")).unwrap();
        cfg.daily_loss_state_path = root.join("seq-dl.json");
        cfg.persist_ms = 0;
        cfg.require_arcus_cancel_lease = false;
        cfg.execution_mode = BasisExecutionMode::SequentialBounded;

        let mut shadow =
            ShadowRunnerState::open_with_constraints(cfg, VenueOrderConstraints::default())
                .unwrap();

        let arc = ArcusBookSnapshot {
            source_ms: 100_000,
            receipt_ms: 100_000,
            bid_px: Decimal::new(9998, 2),
            bid_sz: Decimal::from(5),
            ask_px: Decimal::new(10000, 2),
            ask_sz: Decimal::from(5),
        };
        let hl = hyperliquid::ValidatedBook {
            bbo: hyperliquid::BestBidAsk {
                coin: "xyz:ANT".into(),
                timestamp_ms: 100_000,
                bid: Decimal::new(10025, 2),
                bid_size: Decimal::from(5),
                ask: Decimal::new(10027, 2),
                ask_size: Decimal::from(5),
            },
            bids: vec![(Decimal::new(10025, 2), Decimal::from(5))],
            asks: vec![(Decimal::new(10027, 2), Decimal::from(5))],
        };

        let act = shadow
            .step(100_000, 100_000, 100_000, &arc, &hl, true)
            .unwrap();
        assert!(matches!(act, BasisAction::EnterPairIoc { .. }));
        assert_eq!(shadow.simulated_fills, 1);
        assert_eq!(shadow.sim_inv_arc, -shadow.sim_inv_xyz);
        let is_rec = shadow.last_is_record.as_ref().expect("IS record emitted");
        assert_eq!(is_rec.execution_mode, BasisExecutionMode::SequentialBounded);
        assert_eq!(is_rec.leg1_venue, BasisVenue::Arcus);
        assert_eq!(is_rec.leg2_venue, BasisVenue::Hyperliquid);
        assert_eq!(is_rec.leg1_filled_qty, is_rec.leg2_filled_qty);
        assert!(is_rec.explicit_fees_bps > 0.0);

        fs::remove_dir_all(root).unwrap();
    }
}
