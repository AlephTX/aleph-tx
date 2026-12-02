//! Dedicated **Method 2 (`Arcus Passive PostOnly Maker x Lighter-RH Standard Taker Hedge`)**
//! Runner (`--check`, `--probe-public`, `--replay`, `--shadow`, `--canary-preflight`, `--canary`).
//!
//! Fail-closed safety separation:
//!   - `--check <config.toml>`: offline TOML & topology validation (rejects `hedge_delay_ms == 0`,
//!     unsafe sizing/budgets, or malformed live flags).
//!   - `--probe-public`: zero-credential read-only Arcus + Lighter-RH BBO & REST latency probe.
//!   - `--replay <config.toml> --tape <jsonl> [--strict-through-prob P]`: offline deterministic
//!     P0 replay with pre-install `hedge_delay_ms`, single-use L1 depth budget, and `declared_end_ms`.
//!   - `--shadow <config.toml> [--duration-secs N]`: zero-credential read-only public/SHM shadow loop.
//!   - `--canary-preflight <config.toml> --env <env_file>`: read-only account, fee-tier, balance,
//!     margin, and clean-journal check (ZERO orders).
//!   - `--canary <config.toml> --env <env_file> --confirm-live-canary`: guarded small-notional live
//!     canary using `ArcusTrading` + `CancelLease` + `LighterTrading` IOC hedge + `ExecutionJournal` +
//!     `DailyLossGuard` (refuses if `dry_run = true`, `live_enabled = false`, missing
//!     `--confirm-live-canary`, or dirty journal).

use aleph_tx::daily_loss::{DailyLossGuard, utc_day_now};
use aleph_tx::exchange::{
    OrderParams as LighterOrderParams, OrderType as LighterOrderType, Side as LighterSide,
};
use aleph_tx::exchanges::arcus::{
    self, Account as ArcusAccount, ArcusInfo, ArcusSigner, ArcusTrading, CancelLease,
    CancelLeasePolicy, ExecutionError, HistoryWindow, LimitOrder as ArcusLimitOrder,
    Market as ArcusMarket, Network as ArcusNetwork, Order as ArcusOrder, Side as ArcusSide,
    TimeInForce as ArcusTif,
    private_ws::{
        ArcusPrivateWs, ArcusPrivateWsConfig, ArcusWsPosition, PrivateOrderSide, PrivateWsEvent,
    },
};
use aleph_tx::exchanges::lighter::trading::{LighterCredentials, LighterDomain, LighterTrading};
use aleph_tx::execution::{
    DefensiveMode, ExecutionIntentKind, ExecutionJournal, JournalNs, MonotonicNs,
    PreTradeRiskPipeline, RiskCheckInput,
};
use aleph_tx::order_budget::{
    ARCUS_IP_WEIGHT_ACCOUNT, ARCUS_IP_WEIGHT_FILLS_BASE, ARCUS_IP_WEIGHT_OPEN_ORDERS_BASE,
    ARCUS_IP_WEIGHT_OPEN_ORDERS_MAX, ARCUS_IP_WEIGHT_ORDER, ARCUS_IP_WEIGHT_ORDERS_BASE,
    ARCUS_IP_WEIGHT_ORDERS_MAX, ARCUS_IP_WEIGHT_POSITIONS, ARCUS_IP_WEIGHT_RATE_LIMIT,
    ARCUS_LIST_PAGE_MAX_ROWS, ArcusColdStartPacerConfig, ArcusThreePoolBudget,
    DEFAULT_SHARED_QUOTA_CAPACITY, IpReadBucketGuard, LighterStandardBudget, LighterTxType,
    OrderIntentClass, SharedQuotaBacking, arcus_fills_post_flight_weight,
    arcus_open_orders_post_flight_weight, arcus_orders_post_flight_weight,
};
use aleph_tx::shm_reader::{NUM_SYMBOLS, ShmReader};
use aleph_tx::strategy::arcus_rh_turnover::{
    ARCUS_JOURNAL_VENUE, ArcusMakerOms, ArcusRhTurnoverConfig, ArcusRhTurnoverEngine,
    CancelRpcOutcome, DirectLookup, HistoryLookup, LIGHTER_RH_JOURNAL_VENUE,
    MAX_UNRESOLVED_EVIDENCE_ROUNDS, OrderIdentityLookup, OrderSide, QuoteActionKind,
    ReconcileOrderAction, TrackedMakerOrder, TurnoverReplayEvent, VenueBook, VenueOrderSnapshot,
    format_arcus_client_id, is_terminal_order_status, journal_ns_from_ms, lock_state_file,
    round_price_to_tick, round_qty_down_to_lot, run_deterministic_replay,
    turnover_intent_accepted_record, turnover_intent_not_sent_record, turnover_intent_open_record,
    turnover_intent_terminal_record, turnover_session_start_record, turnover_shutdown_audit,
};
use aleph_tx::venues::{
    CapabilityAssetScope, CrossStablecoinHedgePolicy, audited_execution_capabilities,
    select_execution_topology_with_policy,
};
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use ed25519_dalek::SigningKey;
use futures::FutureExt;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::Deserialize;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::future::Future;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const USAGE: &str = "Usage: arcus_rh_turnover --check <config.toml> | --probe-public [--samples N] [--arcus-symbol S] [--rh-market-id ID] | --replay <config.toml> --tape <jsonl> [--strict-through-prob P] | --shadow <config.toml> [--duration-secs N] | --canary-preflight <config.toml> --env <env_file> | --canary <config.toml> --env <env_file> --confirm-live-canary";

const CRED_KEYS: &[&str] = &[
    "ARCUS_ACCOUNT_ADDRESS",
    "ARCUS_ACCOUNT_INDEX",
    "ARCUS_API_PRIVATE_KEY",
    "LIGHTER_ACCOUNT_INDEX",
    "LIGHTER_PRIVATE_KEY",
    "API_KEY_PRIVATE_KEY",
    "LIGHTER_API_KEY_INDEX",
    "LIGHTER_CHAIN_ID",
    "LIGHTER_BASE_URL",
    "LIGHTER_CANCEL_PRIVATE_KEY",
    "LIGHTER_CANCEL_API_KEY_INDEX",
    "LIGHTER_TAKER_PRIVATE_KEY",
    "LIGHTER_TAKER_API_KEY_INDEX",
    "LIGHTER_L1_ADDRESS",
];

#[derive(Debug, PartialEq)]
enum Command {
    Check {
        config: PathBuf,
    },
    ProbePublic {
        samples: usize,
        arcus_symbol: String,
        rh_market_id: i64,
    },
    Replay {
        config: PathBuf,
        tape: PathBuf,
        strict_through_prob: f64,
    },
    Shadow {
        config: PathBuf,
        duration_secs: u64,
    },
    CanaryPreflight {
        config: PathBuf,
        env_path: PathBuf,
    },
    CanaryLive {
        config: PathBuf,
        env_path: PathBuf,
        confirm_live_canary: bool,
    },
}

fn parse_command(args: &[String]) -> Result<Command> {
    let Some(first) = args.first().map(String::as_str) else {
        bail!("{USAGE}");
    };
    match first {
        "--check" => {
            if args.len() == 2 {
                Ok(Command::Check {
                    config: PathBuf::from(&args[1]),
                })
            } else if args.len() == 3 && args[1] == "--config" {
                Ok(Command::Check {
                    config: PathBuf::from(&args[2]),
                })
            } else {
                bail!("{USAGE}");
            }
        }
        "--probe-public" => {
            let mut samples = 5_usize;
            let mut arcus_symbol = String::from("NVDA-USD");
            let mut rh_market_id = 15_i64;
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
                    "--rh-market-id" => {
                        i += 1;
                        rh_market_id = args.get(i).context("missing --rh-market-id")?.parse()?;
                    }
                    other => bail!("unknown flag {other}\n{USAGE}"),
                }
                i += 1;
            }
            Ok(Command::ProbePublic {
                samples,
                arcus_symbol,
                rh_market_id,
            })
        }
        "--replay" => {
            ensure!(args.len() >= 2, "{USAGE}");
            let config = PathBuf::from(&args[1]);
            let mut tape: Option<PathBuf> = None;
            let mut strict_through_prob = 0.0_f64;
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--tape" => {
                        i += 1;
                        tape = Some(PathBuf::from(args.get(i).context("missing --tape path")?));
                    }
                    "--strict-through-prob" => {
                        i += 1;
                        strict_through_prob = args
                            .get(i)
                            .context("missing --strict-through-prob value")?
                            .parse()?;
                    }
                    other => bail!("unknown flag {other}\n{USAGE}"),
                }
                i += 1;
            }
            Ok(Command::Replay {
                config,
                tape: tape.context("--tape <jsonl> is required with --replay")?,
                strict_through_prob,
            })
        }
        "--shadow" => {
            ensure!(args.len() >= 2, "{USAGE}");
            let config = PathBuf::from(&args[1]);
            let mut duration_secs = 0_u64;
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
                    other => bail!("unknown flag {other}\n{USAGE}"),
                }
                i += 1;
            }
            Ok(Command::Shadow {
                config,
                duration_secs,
            })
        }
        "--canary-preflight" | "--canary" => {
            let is_live = first == "--canary";
            ensure!(args.len() >= 2, "{USAGE}");
            let config = PathBuf::from(&args[1]);
            let mut env_path: Option<PathBuf> = None;
            let mut confirm_live_canary = false;
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--env" => {
                        i += 1;
                        env_path = Some(PathBuf::from(args.get(i).context("missing --env path")?));
                    }
                    "--confirm-live-canary" => confirm_live_canary = true,
                    other => bail!("unknown flag {other}\n{USAGE}"),
                }
                i += 1;
            }
            let env_path = env_path.context("--env <file> is required")?;
            if is_live {
                ensure!(
                    confirm_live_canary,
                    "--canary requires explicit --confirm-live-canary authorization flag"
                );
                Ok(Command::CanaryLive {
                    config,
                    env_path,
                    confirm_live_canary,
                })
            } else {
                Ok(Command::CanaryPreflight { config, env_path })
            }
        }
        _ => bail!("{USAGE}"),
    }
}

fn load_config(path: &Path) -> Result<ArcusRhTurnoverConfig> {
    let raw =
        fs::read_to_string(path).with_context(|| format!("read config {}", path.display()))?;
    let cfg: ArcusRhTurnoverConfig =
        toml::from_str(&raw).with_context(|| format!("parse TOML {}", path.display()))?;
    cfg.validate()?;
    Ok(cfg)
}

fn unix_ms() -> Result<u64> {
    Ok(u64::try_from(
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
    )?)
}

fn latency_stats_ms(mut samples: Vec<f64>) -> (f64, f64, f64) {
    samples.sort_by(|a, b| a.total_cmp(b));
    let n = samples.len();
    let min = samples[0];
    let p50 = samples[n / 2];
    let p95 = samples[((n as f64) * 0.95).ceil().min(n as f64) as usize - 1];
    (min, p50, p95)
}

fn arcus_network(network: &str) -> Result<ArcusNetwork> {
    match network {
        "mainnet" => Ok(ArcusNetwork::Mainnet),
        "testnet" => Ok(ArcusNetwork::Testnet),
        other => bail!("unsupported network '{other}'"),
    }
}

fn lighter_rh_base_url(network: &str) -> Result<&'static str> {
    match network {
        "mainnet" => Ok(LighterDomain::RobinhoodMainnet.rest_url()),
        "testnet" => Ok(LighterDomain::CoreTestnet.rest_url()),
        other => bail!("unsupported network '{other}'"),
    }
}

#[derive(Debug, Clone, Deserialize)]
struct RhOrderBookLevel {
    price: String,
    remaining_base_amount: String,
}

#[derive(Debug, Clone, Deserialize)]
struct RhOrderBookOrdersResp {
    code: i32,
    bids: Vec<RhOrderBookLevel>,
    asks: Vec<RhOrderBookLevel>,
}

#[derive(Debug, Clone, Deserialize)]
struct RhMarketDetail {
    market_id: i64,
    symbol: String,
    market_type: String,
    status: String,
    size_decimals: u8,
    price_decimals: u8,
}

#[derive(Debug, Clone, Deserialize)]
struct RhMarketDetailsResp {
    order_book_details: Vec<RhMarketDetail>,
}

#[derive(Debug, Clone, Deserialize)]
struct RhAccountPosition {
    market_id: i64,
    symbol: String,
    sign: i8,
    position: String,
    #[serde(default)]
    unrealized_pnl: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct RhAccountEntry {
    index: i64,
    #[serde(default)]
    account_type: Option<i64>,
    #[serde(default)]
    collateral: Option<String>,
    #[serde(default)]
    available_balance: Option<String>,
    #[serde(default)]
    total_asset_value: Option<String>,
    #[serde(default)]
    positions: Vec<RhAccountPosition>,
    #[serde(default)]
    transaction_time: u64,
}

#[derive(Debug, Clone, Deserialize)]
struct RhAccountsResp {
    code: i32,
    accounts: Vec<RhAccountEntry>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ArcusAccountStatsFeeTier {
    #[serde(default)]
    level: Option<serde_json::Value>,
    #[serde(default)]
    fee_discount_ppm: Option<u64>,
    #[serde(default)]
    maker_fee_ppm: Option<String>,
    #[serde(default)]
    taker_fee_ppm: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ArcusAccountStatsResp {
    #[serde(default)]
    trading_fee_tier: Option<ArcusAccountStatsFeeTier>,
}

fn build_http_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .user_agent("AlephTX/ArcusRhTurnover")
        .build()?)
}

async fn fetch_rh_market_detail(
    client: &reqwest::Client,
    base_url: &str,
    market_id: i64,
) -> Result<RhMarketDetail> {
    let url = format!("{base_url}/api/v1/orderBookDetails?market_id={market_id}");
    let resp: RhMarketDetailsResp = client
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let detail = resp
        .order_book_details
        .into_iter()
        .find(|m| m.market_id == market_id)
        .with_context(|| format!("Lighter-RH market {market_id} not found"))?;
    ensure!(
        detail.market_type == "perp" && detail.status == "active",
        "Lighter-RH market {market_id} ({}) is not an active perp (type={}, status={})",
        detail.symbol,
        detail.market_type,
        detail.status
    );
    Ok(detail)
}

async fn fetch_rh_bbo(
    client: &reqwest::Client,
    base_url: &str,
    market_id: i64,
) -> Result<VenueBook> {
    let url = format!("{base_url}/api/v1/orderBookOrders?market_id={market_id}&limit=1");
    let resp: RhOrderBookOrdersResp = client
        .get(url)
        .header(reqwest::header::CACHE_CONTROL, "no-cache")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(
        resp.code == 200,
        "Lighter-RH orderBookOrders returned code {}",
        resp.code
    );
    let bid = resp.bids.first().context("Lighter-RH missing best bid")?;
    let ask = resp.asks.first().context("Lighter-RH missing best ask")?;
    let now_ms = unix_ms()?;
    let book = VenueBook {
        bid_px: bid.price.parse()?,
        ask_px: ask.price.parse()?,
        bid_sz: bid.remaining_base_amount.parse()?,
        ask_sz: ask.remaining_base_amount.parse()?,
        source_ms: now_ms,
        receipt_ms: now_ms,
    };
    ensure!(book.is_valid(), "invalid Lighter-RH BBO");
    Ok(book)
}

fn to_arcus_venue_book(book: &arcus::Book, receipt_ms: u64) -> Result<VenueBook> {
    let bid = book.best_bid.as_ref().context("Arcus missing best_bid")?;
    let ask = book.best_ask.as_ref().context("Arcus missing best_ask")?;
    let vb = VenueBook {
        bid_px: bid.price.to_f64().context("Arcus bid price overflow")?,
        ask_px: ask.price.to_f64().context("Arcus ask price overflow")?,
        bid_sz: bid.size.to_f64().context("Arcus bid size overflow")?,
        ask_sz: ask.size.to_f64().context("Arcus ask size overflow")?,
        source_ms: book.timestamp / 1_000,
        receipt_ms,
    };
    ensure!(vb.is_valid(), "invalid Arcus BBO");
    Ok(vb)
}

fn run_check(config_path: &Path) -> Result<serde_json::Value> {
    let cfg = load_config(config_path)?;
    cfg.validate_shm_required()?;
    if let Some(ref dir) = cfg.rh_shared_quota_dir {
        ensure!(
            !dir.as_os_str().is_empty() && !dir.to_string_lossy().trim().is_empty(),
            "rh_shared_quota_dir must be non-empty when configured"
        );
    }
    let caps = audited_execution_capabilities();
    let arc_cap = caps
        .iter()
        .find(|c| {
            c.venue_id == "arcus"
                && c.tier == "level_0"
                && c.asset_scope == CapabilityAssetScope::Equity
        })
        .context("missing audited Arcus Equity level_0 capability")?;
    let rh_cap = caps
        .iter()
        .find(|c| c.venue_id == "lighter_robinhood" && c.tier == "standard")
        .context("missing audited lighter_robinhood standard capability")?;

    let allowed_pairs = if arc_cap
        .settlement_currency
        .eq_ignore_ascii_case(rh_cap.settlement_currency)
    {
        Vec::new()
    } else {
        vec![(
            arc_cap.settlement_currency.to_owned(),
            rh_cap.settlement_currency.to_owned(),
        )]
    };
    let mut policy = CrossStablecoinHedgePolicy {
        allowed_pairs,
        ..Default::default()
    };
    policy.tail_risk.depeg_reduce_only_bps = cfg.max_usdg_usdc_divergence_bps;
    policy.tail_risk.depeg_halt_bps = (cfg.max_usdg_usdc_divergence_bps * 2.0).min(75.0);
    policy.tail_risk.max_peg_age_ms = cfg.max_peg_age_ms;

    // Validate topology compatibility offline using synthetic healthy snapshots.
    // Arcus × Lighter-RH is same-currency USDG/USDG collateral; keep both USDG and USDC
    // peg samples so policy validation works seamlessly before and after `venues.rs` aligns
    // Arcus's settlement currency to USDG.
    let now_ms = 1_800_000_000_000_u64;
    let venues = [
        aleph_tx::strategy::tail_risk::VenueMarginSnapshot {
            venue: "arcus".to_owned(),
            collateral_asset: "USDG".to_owned(),
            equity_usd: cfg.allocated_capital_usd * 0.5,
            margin_used_usd: 0.0,
            liquidation_distance_bps: None,
            adl_level: aleph_tx::strategy::tail_risk::AdlRiskLevel::Low,
        },
        aleph_tx::strategy::tail_risk::VenueMarginSnapshot {
            venue: "lighter_robinhood".to_owned(),
            collateral_asset: "USDG".to_owned(),
            equity_usd: cfg.allocated_capital_usd * 0.5,
            margin_used_usd: 0.0,
            liquidation_distance_bps: None,
            adl_level: aleph_tx::strategy::tail_risk::AdlRiskLevel::Low,
        },
    ];
    let pegs = [
        aleph_tx::strategy::tail_risk::StablecoinPegSample {
            asset: "USDC".to_owned(),
            price_usd: 1.0,
            available_at_ms: now_ms,
        },
        aleph_tx::strategy::tail_risk::StablecoinPegSample {
            asset: "USDC".to_owned(),
            price_usd: 1.0,
            available_at_ms: now_ms,
        },
        aleph_tx::strategy::tail_risk::StablecoinPegSample {
            asset: "USDG".to_owned(),
            price_usd: 1.0,
            available_at_ms: now_ms,
        },
        aleph_tx::strategy::tail_risk::StablecoinPegSample {
            asset: "USDG".to_owned(),
            price_usd: 1.0,
            available_at_ms: now_ms,
        },
    ];
    let topo = select_execution_topology_with_policy(
        arc_cap, rh_cap, false, now_ms, &venues, &pegs, &policy,
    )?;

    Ok(json!({
        "status": "Configuration OK",
        "network": cfg.network,
        "symbol": cfg.symbol,
        "arcus_symbol": cfg.arcus_symbol,
        "lighter_rh_market_id": cfg.lighter_rh_market_id,
        "symbol_id": cfg.symbol_id,
        "dry_run": cfg.dry_run,
        "live_enabled": cfg.live_enabled,
        "shm_enabled": cfg.shm_enabled,
        "private_ws_enabled": cfg.private_ws_enabled,
        "bbo_shm_path": cfg.bbo_shm_path,
        "require_arcus_cancel_lease": cfg.require_arcus_cancel_lease,
        "cancel_lease_lifetime_secs": cfg.cancel_lease_lifetime_secs,
        "cancel_lease_refresh_after_secs": cfg.cancel_lease_refresh_after_secs,
        "cancel_lease_stop_before_expiry_secs": cfg.cancel_lease_stop_before_expiry_secs,
        "hedge_delay_ms": cfg.hedge_delay_ms,
        "live_hedge_dispatch_delay_ms": cfg.live_hedge_dispatch_delay_ms,
        "replay_hedge_delay_ms": cfg.effective_replay_hedge_delay_ms(),
        "clip_usd": cfg.clip_usd,
        "max_inventory_usd": cfg.max_inventory_usd,
        "allocated_capital_usd": cfg.allocated_capital_usd,
        "max_daily_loss_usd": cfg.max_daily_loss_usd,
        "max_net_unhedged_usd": cfg.effective_max_net_unhedged_usd(),
        "lot_size": cfg.lot_size,
        "lot_step_check": "venue size steps are verified at --canary-preflight and --canary startup",
        "entry_edge_bps": cfg.entry_edge_bps,
        "max_cost_per_million_usd": cfg.max_cost_per_million_usd,
        "max_usdg_usdc_divergence_bps": cfg.max_usdg_usdc_divergence_bps,
        "rh_shared_quota_dir": cfg.rh_shared_quota_dir,
        "forbidden_shared_l1_addresses_count": cfg.forbidden_shared_l1_addresses.len(),
        "topology": topo.topology,
    }))
}

async fn run_probe_public(samples: usize, arcus_symbol: &str, rh_market_id: i64) -> Result<()> {
    let arc_info = ArcusInfo::new(ArcusNetwork::Mainnet)?;
    let http = build_http_client()?;
    let rh_url = LighterDomain::RobinhoodMainnet.rest_url();

    let arc_markets = arc_info.markets().await?;
    let arc_market = arc_markets
        .iter()
        .find(|m| m.market_display_name.eq_ignore_ascii_case(arcus_symbol))
        .with_context(|| format!("unknown Arcus market {arcus_symbol}"))?;
    let rh_market = fetch_rh_market_detail(&http, rh_url, rh_market_id).await?;

    let mut arc_rtts = Vec::with_capacity(samples);
    let mut rh_rtts = Vec::with_capacity(samples);
    let mut last_arc: Option<VenueBook> = None;
    let mut last_rh: Option<VenueBook> = None;

    for _ in 0..samples {
        let t0 = Instant::now();
        let b = arc_info.bbo(&arc_market.market_display_name).await?;
        arc_rtts.push(t0.elapsed().as_secs_f64() * 1_000.0);
        last_arc = Some(to_arcus_venue_book(&b, unix_ms()?)?);

        let t1 = Instant::now();
        let rh = fetch_rh_bbo(&http, rh_url, rh_market_id).await?;
        rh_rtts.push(t1.elapsed().as_secs_f64() * 1_000.0);
        last_rh = Some(rh);
    }

    let arc = last_arc.context("no Arcus sample")?;
    let rh = last_rh.context("no Lighter-RH sample")?;
    let (arc_min, arc_p50, arc_p95) = latency_stats_ms(arc_rtts);
    let (rh_min, rh_p50, rh_p95) = latency_stats_ms(rh_rtts);

    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "probe": "arcus_rh_turnover_public_read_only",
            "samples": samples,
            "arcus": {
                "symbol": arc_market.market_display_name,
                "market_id": arc_market.market_id,
                "status": arc_market.status,
                "tick_size": arc_market.tick_size.to_string(),
                "step_size": arc_market.step_size.to_string(),
                "min_order_notional": arc_market.min_order_notional.to_string(),
                "bid": arc.bid_px,
                "ask": arc.ask_px,
                "bid_sz": arc.bid_sz,
                "ask_sz": arc.ask_sz,
                "spread_bps": (arc.ask_px - arc.bid_px) / arc.mid() * 10_000.0,
                "rtt_ms": { "min": arc_min, "p50": arc_p50, "p95": arc_p95 },
            },
            "lighter_robinhood": {
                "symbol": rh_market.symbol,
                "market_id": rh_market.market_id,
                "price_decimals": rh_market.price_decimals,
                "size_decimals": rh_market.size_decimals,
                "bid": rh.bid_px,
                "ask": rh.ask_px,
                "bid_sz": rh.bid_sz,
                "ask_sz": rh.ask_sz,
                "spread_bps": (rh.ask_px - rh.bid_px) / rh.mid() * 10_000.0,
                "rtt_ms": { "min": rh_min, "p50": rh_p50, "p95": rh_p95 },
            },
            "mid_basis_bps": (arc.mid() / rh.mid() - 1.0) * 10_000.0,
        }))?
    );
    Ok(())
}

fn read_tape(path: &Path) -> Result<Vec<TurnoverReplayEvent>> {
    let file = fs::File::open(path).with_context(|| format!("open tape {}", path.display()))?;
    let reader = BufReader::new(file);
    let mut out = Vec::new();
    for (idx, line) in reader.lines().enumerate() {
        let line = line.with_context(|| format!("read {}:{}", path.display(), idx + 1))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let ev: TurnoverReplayEvent = serde_json::from_str(trimmed)
            .with_context(|| format!("parse {}:{}", path.display(), idx + 1))?;
        out.push(ev);
    }
    Ok(out)
}

fn run_replay(config_path: &Path, tape_path: &Path, strict_through_prob: f64) -> Result<()> {
    let cfg = load_config(config_path)?;
    let events = read_tape(tape_path)?;
    let report = run_deterministic_replay(cfg, &events, strict_through_prob)?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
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

fn parse_rh_equity(acct: &RhAccountEntry) -> Result<f64> {
    if let Some(tav) = acct.total_asset_value.as_deref()
        && !tav.trim().is_empty()
    {
        let parsed: f64 = tav
            .parse()
            .with_context(|| format!("invalid Lighter-RH total_asset_value '{tav}'"))?;
        if parsed.is_finite() && parsed > 0.0 {
            return Ok(parsed);
        }
    }
    let collateral: f64 = acct
        .collateral
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("0")
        .parse()
        .context("invalid Lighter-RH collateral")?;
    let upnl: f64 = acct
        .positions
        .iter()
        .filter_map(|p| p.unrealized_pnl.as_deref())
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.parse::<f64>())
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("invalid Lighter-RH unrealized_pnl")?
        .into_iter()
        .sum();
    let eq = collateral + upnl;
    ensure!(
        eq.is_finite() && eq > 0.0,
        "non-positive Lighter-RH equity ({eq})"
    );
    Ok(eq)
}

fn read_shm_books_raw(
    reader: &mut ShmReader,
    cfg: &ArcusRhTurnoverConfig,
    now_ms: u64,
) -> (VenueBook, VenueBook) {
    let slots = reader.read_all_exchanges(cfg.symbol_id);
    let arc = &slots[usize::from(cfg.arcus_exchange_id)].1;
    let rh = &slots[usize::from(cfg.lighter_rh_exchange_id)].1;
    let arc_vb = VenueBook {
        bid_px: arc.bid_price,
        ask_px: arc.ask_price,
        bid_sz: arc.bid_size,
        ask_sz: arc.ask_size,
        source_ms: arc.timestamp_ns / 1_000_000,
        receipt_ms: now_ms,
    };
    let rh_vb = VenueBook {
        bid_px: rh.bid_price,
        ask_px: rh.ask_price,
        bid_sz: rh.bid_size,
        ask_sz: rh.ask_size,
        source_ms: rh.timestamp_ns / 1_000_000,
        receipt_ms: now_ms,
    };
    (arc_vb, rh_vb)
}

async fn run_shadow_loop(
    cfg: &ArcusRhTurnoverConfig,
    shm_reader: &mut ShmReader,
    duration_secs: u64,
    shutdown: impl Future<Output = &'static str>,
) -> Result<(
    u64,
    u64,
    aleph_tx::strategy::arcus_rh_turnover::EngineMetricsSnapshot,
)> {
    cfg.validate_shm_required()?;
    let mut engine = ArcusRhTurnoverEngine::new(cfg.clone())?;
    let _guard = DailyLossGuard::open(
        None,
        cfg.daily_loss_limit_pct,
        cfg.allocated_capital_usd,
        utc_day_now(),
    )?;

    let started = Instant::now();
    let deadline = (duration_secs > 0).then(|| started + Duration::from_secs(duration_secs));
    tokio::pin!(shutdown);
    let mut polls = 0_u64;
    let mut quotes_emitted = 0_u64;

    loop {
        let now_ms = unix_ms()?;
        // Mandatory dual-leg SHM BBO: never fall back to REST.
        // Missing/invalid/stale SHM books trigger `engine.on_book` defensive cancel & block new entries.
        let (arc_book, rh_book) = read_shm_books_raw(shm_reader, cfg, now_ms);
        polls += 1;
        let step = engine.on_book(now_ms, arc_book, rh_book)?;
        for act in step.quote_slice().iter().flatten() {
            quotes_emitted += 1;
            if let QuoteActionKind::Cancel { side, order_seq } = *act {
                // Shadow never posts live orders; acknowledge simulated cancels immediately.
                engine.on_cancel_ack(unix_ms()?, side, Some(order_seq))?;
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
    Ok((polls, quotes_emitted, engine.metrics()))
}

async fn run_shadow(config_path: &Path, duration_secs: u64) -> Result<()> {
    let cfg = load_config(config_path)?;
    cfg.validate_shm_required()?;
    let arc_net = arcus_network(&cfg.network)?;
    let rh_url = lighter_rh_base_url(&cfg.network)?;
    let arc_info = ArcusInfo::new(arc_net)?;
    let http = build_http_client()?;

    let arc_markets = arc_info.markets().await?;
    let _arc_market = arc_markets
        .iter()
        .find(|m| {
            m.market_display_name
                .eq_ignore_ascii_case(&cfg.arcus_symbol)
        })
        .with_context(|| format!("unknown Arcus market {}", cfg.arcus_symbol))?;
    let _rh_market = fetch_rh_market_detail(&http, rh_url, cfg.lighter_rh_market_id).await?;

    let mut shm_reader = ShmReader::open(&cfg.bbo_shm_path, NUM_SYMBOLS)
        .with_context(|| format!("--shadow requires BBO SHM at {}", cfg.bbo_shm_path))?;
    let shutdown = registered_shutdown()?;
    let (polls, quotes_emitted, metrics) =
        run_shadow_loop(&cfg, &mut shm_reader, duration_secs, shutdown).await?;

    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "mode": "shadow_summary",
            "symbol": cfg.symbol,
            "arcus_symbol": cfg.arcus_symbol,
            "shm_enabled": cfg.shm_enabled,
            "polls": polls,
            "quotes_emitted": quotes_emitted,
            "metrics": metrics,
        }))?
    );
    Ok(())
}

// Non-mutating dotenv loader (never writes credentials into process env).
#[allow(deprecated)]
fn read_env_map(path: &Path) -> Result<HashMap<String, String>> {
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

fn parse_arcus_creds(
    env_map: &HashMap<String, String>,
) -> Result<(ArcusAccount, SigningKey, u8, String)> {
    let addr = env_map
        .get("ARCUS_ACCOUNT_ADDRESS")
        .filter(|s| !s.is_empty())
        .context("missing ARCUS_ACCOUNT_ADDRESS")?
        .clone();
    let idx: u8 = env_map
        .get("ARCUS_ACCOUNT_INDEX")
        .map(String::as_str)
        .unwrap_or("0")
        .parse()
        .context("invalid ARCUS_ACCOUNT_INDEX")?;
    let key_hex = env_map
        .get("ARCUS_API_PRIVATE_KEY")
        .filter(|s| !s.is_empty())
        .context("missing ARCUS_API_PRIVATE_KEY")?;
    let mut key_bytes = [0_u8; 32];
    hex::decode_to_slice(
        key_hex.strip_prefix("0x").unwrap_or(key_hex),
        &mut key_bytes,
    )
    .map_err(|_| anyhow::anyhow!("ARCUS_API_PRIVATE_KEY must be a 32-byte hex signing key"))?;
    let account = ArcusAccount::new(&addr, idx)?;
    Ok((account, SigningKey::from_bytes(&key_bytes), idx, addr))
}

fn validate_lighter_rh_env(
    cfg: &ArcusRhTurnoverConfig,
    env_map: &HashMap<String, String>,
) -> Result<(i64, i32)> {
    let expected_chain = match cfg.network.as_str() {
        "mainnet" => 466324_i32,
        "testnet" => 300_i32,
        other => bail!("unsupported network {other}"),
    };
    let chain_id: i32 = env_map
        .get("LIGHTER_CHAIN_ID")
        .filter(|s| !s.is_empty())
        .map(|s| s.parse())
        .transpose()?
        .unwrap_or(expected_chain);
    ensure!(
        chain_id == expected_chain,
        "LIGHTER_CHAIN_ID ({chain_id}) does not match {} Robinhood domain ({expected_chain})",
        cfg.network
    );
    let account_index: i64 = env_map
        .get("LIGHTER_ACCOUNT_INDEX")
        .filter(|s| !s.is_empty())
        .context("missing LIGHTER_ACCOUNT_INDEX")?
        .parse()?;
    ensure!(account_index > 0, "LIGHTER_ACCOUNT_INDEX must be > 0");
    let _creds = LighterCredentials::from_env(|k| env_map.get(k).cloned())?;
    Ok((account_index, chain_id))
}

/// Fail-closed isolation check ensuring Track 3 never shares an L1 EVM address with forbidden
/// addresses (e.g., Track 2's L1 wallet).
pub fn validate_l1_address_isolation(own_l1_address: &str, forbidden: &[String]) -> Result<()> {
    if forbidden.is_empty() {
        return Ok(());
    }
    let own = own_l1_address.trim();
    ensure!(
        !own.is_empty(),
        "L1 address isolation failed: own L1 address is empty while forbidden_shared_l1_addresses is non-empty"
    );
    for entry in forbidden {
        let banned = entry.trim();
        ensure!(
            !banned.is_empty(),
            "L1 address isolation failed: forbidden_shared_l1_addresses contains an empty entry"
        );
        ensure!(
            !own.eq_ignore_ascii_case(banned),
            "HOLD: Track 3 L1 address {own} matches forbidden shared L1 address {banned}"
        );
    }
    Ok(())
}

fn validate_env_l1_isolation(
    cfg: &ArcusRhTurnoverConfig,
    arc_addr: &str,
    env_map: &HashMap<String, String>,
) -> Result<()> {
    if cfg.forbidden_shared_l1_addresses.is_empty() {
        return Ok(());
    }
    validate_l1_address_isolation(arc_addr, &cfg.forbidden_shared_l1_addresses)?;
    let lighter_l1 = env_map
        .get("LIGHTER_L1_ADDRESS")
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "L1 address isolation failed: LIGHTER_L1_ADDRESS must be set in env when forbidden_shared_l1_addresses is non-empty"
            )
        })?;
    validate_l1_address_isolation(lighter_l1, &cfg.forbidden_shared_l1_addresses)?;
    Ok(())
}

fn build_rh_budget(cfg: &ArcusRhTurnoverConfig) -> Result<LighterStandardBudget> {
    let mut rh_budget = LighterStandardBudget::new(45, 60_000, 1)?;
    if let Some(ref dir) = cfg.rh_shared_quota_dir {
        ensure!(
            !dir.as_os_str().is_empty() && !dir.to_string_lossy().trim().is_empty(),
            "rh_shared_quota_dir must be non-empty when configured"
        );
        let rest_backing =
            SharedQuotaBacking::open(dir.join("lighter_rest.qta"), DEFAULT_SHARED_QUOTA_CAPACITY)?;
        let create_backing = SharedQuotaBacking::open(
            dir.join("lighter_create.qta"),
            DEFAULT_SHARED_QUOTA_CAPACITY,
        )?;
        let cancel_backing = SharedQuotaBacking::open(
            dir.join("lighter_cancel.qta"),
            DEFAULT_SHARED_QUOTA_CAPACITY,
        )?;
        let modify_backing = SharedQuotaBacking::open(
            dir.join("lighter_modify.qta"),
            DEFAULT_SHARED_QUOTA_CAPACITY,
        )?;
        rh_budget = rh_budget
            .with_shared_backing(rest_backing)
            .with_shared_tx_backing(LighterTxType::CreateOrder, create_backing)
            .with_shared_tx_backing(LighterTxType::CancelOrder, cancel_backing)
            .with_shared_tx_backing(LighterTxType::ModifyOrder, modify_backing);
    }
    Ok(rh_budget)
}

async fn run_canary_preflight(config_path: &Path, env_path: &Path) -> Result<()> {
    let cfg = load_config(config_path)?;
    cfg.validate_shm_required()?;
    ExecutionJournal::check_clean_restart(&cfg.journal_path)?;
    let env_map = read_env_map(env_path)?;
    let (arc_account, _arc_key, arc_idx, arc_addr) = parse_arcus_creds(&env_map)?;
    validate_env_l1_isolation(&cfg, &arc_addr, &env_map)?;
    let (rh_account_idx, rh_chain_id) = validate_lighter_rh_env(&cfg, &env_map)?;

    let arc_net = arcus_network(&cfg.network)?;
    let rh_url = lighter_rh_base_url(&cfg.network)?;
    let arc_info = ArcusInfo::new(arc_net)?;
    let http = build_http_client()?;

    let arc_win = HistoryWindow::default();
    let (arc_markets, rh_market, arc_summary, arc_open, arc_positions, arc_stats_res, rh_acct_resp) =
        tokio::try_join!(
            arc_info.markets(),
            fetch_rh_market_detail(&http, rh_url, cfg.lighter_rh_market_id),
            arc_info.account(&arc_account),
            arc_info.open_orders(&arc_account, &arc_win),
            arc_info.positions(&arc_account),
            async {
                let url = format!("{}/v1/account/stats", arc_net.base_url());
                let resp = http
                    .get(url)
                    .query(&[
                        ("address", arc_addr.to_ascii_lowercase()),
                        ("include", "feeTier".into()),
                    ])
                    .send()
                    .await;
                Ok::<_, anyhow::Error>(match resp {
                    Ok(r) if r.status().is_success() => {
                        r.json::<ArcusAccountStatsResp>().await.ok()
                    }
                    _ => None,
                })
            },
            async {
                let url = format!("{rh_url}/api/v1/account?by=index&value={rh_account_idx}");
                let r: RhAccountsResp = http
                    .get(url)
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await?;
                Ok::<_, anyhow::Error>(r)
            }
        )?;

    let arc_market = arc_markets
        .iter()
        .find(|m| {
            m.market_display_name
                .eq_ignore_ascii_case(&cfg.arcus_symbol)
        })
        .with_context(|| format!("unknown Arcus market {}", cfg.arcus_symbol))?;
    ensure!(
        arc_market.status == "ONLINE" && arc_market.contract_type == "PERPETUAL",
        "Arcus market {} is not ONLINE PERPETUAL",
        cfg.arcus_symbol
    );
    validate_lot_size_steps(
        cfg.lot_size,
        arc_market.step_size,
        rh_size_step(rh_market.size_decimals)?,
    )?;
    ensure!(
        arc_open.is_empty(),
        "Arcus has {} open order(s); preflight requires clean flat book",
        arc_open.len()
    );
    let arc_pos = arc_positions
        .get(&arc_market.market_id)
        .map(|p| p.size)
        .unwrap_or(Decimal::ZERO);
    ensure!(
        arc_pos.is_zero(),
        "Arcus market {} has non-zero position ({arc_pos})",
        cfg.arcus_symbol
    );

    ensure!(
        rh_acct_resp.code == 200,
        "Lighter-RH /api/v1/account returned code {}",
        rh_acct_resp.code
    );
    let rh_acct = rh_acct_resp
        .accounts
        .into_iter()
        .find(|a| a.index == rh_account_idx)
        .context("Lighter-RH account missing from /api/v1/account")?;
    ensure_rh_standard_account(rh_acct.account_type, &cfg)?;
    let rh_pos: f64 = rh_acct
        .positions
        .iter()
        .find(|p| p.market_id == cfg.lighter_rh_market_id)
        .map(|p| -> Result<f64> {
            ensure!(
                p.symbol == rh_market.symbol,
                "Lighter-RH position symbol mismatch: {} != {}",
                p.symbol,
                rh_market.symbol
            );
            let sz: f64 = p.position.parse()?;
            Ok(sz * f64::from(p.sign))
        })
        .transpose()?
        .unwrap_or(0.0);
    ensure!(
        rh_pos.abs() <= 1e-9,
        "Lighter-RH market {} ({}) has non-zero position ({rh_pos})",
        cfg.lighter_rh_market_id,
        rh_market.symbol
    );

    let signer_ready = cfg!(all(target_os = "linux", target_arch = "x86_64"));
    let fee_tier = arc_stats_res
        .as_ref()
        .and_then(|s| s.trading_fee_tier.as_ref());
    let fee_tier_level = fee_tier
        .and_then(|t| t.level.as_ref())
        .map(ToString::to_string);
    let fee_discount_ppm = fee_tier.and_then(|t| t.fee_discount_ppm);
    let arc_maker_fee_ppm = fee_tier.and_then(|t| t.maker_fee_ppm.clone());
    let arc_taker_fee_ppm = fee_tier.and_then(|t| t.taker_fee_ppm.clone());

    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "preflight": "OK",
            "journal_clean": true,
            "network": cfg.network,
            "dry_run": cfg.dry_run,
            "live_enabled": cfg.live_enabled,
            "signer_platform_ready": signer_ready,
            "l1_address_isolated": !cfg.forbidden_shared_l1_addresses.is_empty(),
            "rh_shared_quota_dir": cfg.rh_shared_quota_dir,
            "arcus": {
                "account_index": arc_idx,
                "symbol": arc_market.market_display_name,
                "market_id": arc_market.market_id,
                "equity_usdc": arc_summary.equity.to_string(),
                "free_collateral_usdc": arc_summary.free_collateral.to_string(),
                "open_orders": arc_open.len(),
                "position": arc_pos.to_string(),
                "fee_tier_level": fee_tier_level,
                "fee_discount_ppm": fee_discount_ppm,
                "maker_fee_ppm": arc_maker_fee_ppm,
                "taker_fee_ppm": arc_taker_fee_ppm,
            },
            "lighter_robinhood": {
                "chain_id": rh_chain_id,
                "account_index": rh_account_idx,
                "account_type": rh_acct.account_type,
                "symbol": rh_market.symbol,
                "market_id": rh_market.market_id,
                "collateral_usdg": rh_acct.collateral,
                "available_balance_usdg": rh_acct.available_balance,
                "transaction_time": rh_acct.transaction_time,
                "position": rh_pos,
            },
        }))?
    );
    Ok(())
}

/// Lighter size step `10^-size_decimals` (`orderBookDetails.size_decimals`).
fn rh_size_step(size_decimals: u8) -> Result<Decimal> {
    ensure!(
        size_decimals <= 12,
        "Lighter-RH size_decimals {size_decimals} out of range"
    );
    Ok(Decimal::new(1, u32::from(size_decimals)))
}

/// Require `lot_size` to be a whole multiple of both venues' size steps. Hedges are sized in
/// `lot_size` units and a maker fill is mirrored 1:1 on Lighter-RH, so a lot that either venue
/// cannot represent would be rounded at one venue and leave the legs unequal.
fn validate_lot_size_steps(lot_size: f64, arcus_step: Decimal, rh_step: Decimal) -> Result<()> {
    validate_lot_multiple(lot_size, arcus_step, "Arcus stepSize")?;
    validate_lot_multiple(lot_size, rh_step, "Lighter-RH size step")
}

fn validate_lot_multiple(lot_size: f64, step: Decimal, venue: &str) -> Result<()> {
    let lot = lot_size
        .to_string()
        .parse::<Decimal>()
        .with_context(|| format!("lot_size {lot_size} is not a decimal"))?;
    ensure!(
        lot > Decimal::ZERO && step > Decimal::ZERO && (lot % step).is_zero(),
        "lot_size {lot} is not a multiple of the {venue} {step}"
    );
    Ok(())
}

fn decimal_from_f64_exact(val: f64) -> Result<Decimal> {
    ensure!(val.is_finite(), "non-finite decimal conversion");
    Decimal::from_f64_retain(val).context("Decimal conversion failed")
}

fn to_arcus_side(side: OrderSide) -> ArcusSide {
    match side {
        OrderSide::Buy => ArcusSide::Buy,
        OrderSide::Sell => ArcusSide::Sell,
    }
}

fn to_lighter_side(side: OrderSide) -> LighterSide {
    match side {
        OrderSide::Buy => LighterSide::Buy,
        OrderSide::Sell => LighterSide::Sell,
    }
}

fn build_cancel_lease_policy(cfg: &ArcusRhTurnoverConfig) -> CancelLeasePolicy {
    CancelLeasePolicy {
        lifetime: Duration::from_secs(cfg.cancel_lease_lifetime_secs),
        refresh_after: Duration::from_secs(cfg.cancel_lease_refresh_after_secs),
        stop_before_expiry: Duration::from_secs(cfg.cancel_lease_stop_before_expiry_secs),
        max_clock_step: Duration::from_secs(2),
    }
}

fn parse_retry_after_ms(msg: &str) -> Option<u64> {
    if let Some(pos) = msg.find("retryAfterMs") {
        let tail = &msg[pos + "retryAfterMs".len()..];
        let digits: String = tail
            .chars()
            .skip_while(|c| !c.is_ascii_digit())
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if let Ok(ms) = digits.parse::<u64>() {
            return Some(ms);
        }
    }
    None
}

/// Returns `Some(retry_after_ms)` if the error represents HTTP 429 / HTTP 405 / rate limit.
fn classify_rate_limit_error(err: &anyhow::Error) -> Option<Option<u64>> {
    if let Some(exec_err) = err.downcast_ref::<ExecutionError>() {
        match exec_err {
            ExecutionError::RateLimited { retry_after_ms, .. } => {
                return Some(*retry_after_ms);
            }
            ExecutionError::Rejected {
                status, message, ..
            } if status.as_u16() == 429 || status.as_u16() == 405 => {
                return Some(parse_retry_after_ms(message));
            }
            ExecutionError::Uncertain { message, .. }
                if message.contains("429") || message.contains("405") =>
            {
                return Some(parse_retry_after_ms(message));
            }
            _ => {}
        }
    }
    if let Some(req_err) = err.downcast_ref::<reqwest::Error>()
        && let Some(status) = req_err.status()
        && (status.as_u16() == 429 || status.as_u16() == 405)
    {
        return Some(None);
    }
    let text = err.to_string();
    let lower = text.to_ascii_lowercase();
    if lower.contains("429")
        || lower.contains("http 405")
        || lower.contains("status 405")
        || lower.contains("rate limit")
        || lower.contains("rate-limit")
        || lower.contains("rate_limit")
        || lower.contains("too many requests")
        || lower.contains("throttl")
    {
        return Some(parse_retry_after_ms(&text));
    }
    None
}

fn is_order_not_found_error(err: &anyhow::Error) -> bool {
    if let Some(ExecutionError::Rejected { message, .. }) = err.downcast_ref::<ExecutionError>() {
        let up = message.to_ascii_uppercase();
        return up.contains("ORDER_NOT_FOUND") || up.contains("NOT FOUND");
    }
    let up = err.to_string().to_ascii_uppercase();
    up.contains("ORDER_NOT_FOUND")
}

/// Cumulative filled quantity of an Arcus order, `originalSize − remainingSize` per the order
/// schema. An unparsable value is reported as `None` so callers fall back to the status.
fn arcus_filled_qty(original_size: Decimal, remaining_size: Decimal) -> Option<f64> {
    (original_size - remaining_size)
        .max(Decimal::ZERO)
        .to_f64()
        .filter(|q| q.is_finite())
}

#[derive(Debug, Clone)]
struct ArcusOrderSnap {
    order_id: String,
    client_id: Option<String>,
    status: String,
    remaining_qty: f64,
    filled_qty: Option<f64>,
}

impl ArcusOrderSnap {
    fn from_arcus(ord: ArcusOrder) -> Self {
        Self {
            filled_qty: arcus_filled_qty(ord.original_size, ord.remaining_size),
            order_id: ord.order_id,
            client_id: ord.client_id,
            status: ord.status,
            remaining_qty: ord.remaining_size.to_f64().unwrap_or(0.0),
        }
    }

    fn to_venue_snapshot(&self) -> VenueOrderSnapshot {
        VenueOrderSnapshot {
            order_id: self.order_id.clone(),
            client_id: self.client_id.clone(),
            status: self.status.clone(),
            remaining_qty: self.remaining_qty,
            filled_qty: self.filled_qty,
        }
    }
}

#[derive(Debug, Clone)]
struct ArcusFillSnap {
    trade_id: String,
    order_id: String,
    client_id: Option<String>,
    market_id: u16,
    side: OrderSide,
    qty: f64,
    price: f64,
    fee_usd: Option<f64>,
    created_at_us: u64,
}

#[derive(Debug, Clone)]
struct ArcusPlaceSnap {
    http_status: u16,
    status: String,
    order_id: Option<String>,
    rejection_reason: Option<String>,
}

#[derive(Debug, Clone)]
struct RhAccountSnap {
    position: f64,
    transaction_time: Option<u64>,
    equity_usd: Option<f64>,
    /// Lighter `account_type` from `/api/v1/account` (only read with equity); `0` is Standard.
    account_type: Option<i64>,
}

/// Lighter Standard (`account_type = 0`) is the only tier whose fees (0/0 bp) and limits
/// (60 req/min, 300 ms taker bump) match the live RH cost model and `LighterStandardBudget`.
/// RH fills carry no per-fill fee in this binary's REST path, so the cost breaker books RH fees
/// at `rh_taker_fee_bps`; that estimate is only sound when the account tier is verified.
fn ensure_rh_standard_account(
    account_type: Option<i64>,
    cfg: &ArcusRhTurnoverConfig,
) -> Result<()> {
    match account_type {
        Some(0) => Ok(()),
        Some(other) => bail!(
            "Lighter-RH account_type={other} is not Standard (0); rh_taker_fee_bps={} and the 60 req/min budget assume Standard",
            cfg.rh_taker_fee_bps
        ),
        None => bail!(
            "Lighter-RH account_type missing from /api/v1/account; cannot verify the Standard fee tier"
        ),
    }
}

#[async_trait]
trait CanaryVenueApi: Send + Sync {
    fn arcus_account(&self) -> &ArcusAccount;
    fn arcus_market_id(&self) -> u16;
    fn arcus_ws_url(&self) -> Option<&'static str> {
        None
    }
    async fn arcus_open_orders(&self) -> Result<Vec<ArcusOrderSnap>>;
    async fn arcus_order(&self, order_id: &str) -> Result<Option<ArcusOrderSnap>>;
    /// `GET /v1/orders` for this market, newest-first by `updatedAt`, from `from_us` (inclusive,
    /// on `updatedAt`), one page of up to `ARCUS_LIST_PAGE_MAX_ROWS` rows.
    async fn arcus_order_history(&self, from_us: u64) -> Result<Vec<ArcusOrderSnap>>;
    async fn arcus_fills(&self, window: &HistoryWindow) -> Result<Vec<ArcusFillSnap>>;
    async fn arcus_positions(&self) -> Result<f64>;
    async fn arcus_account_equity(&self) -> Result<f64>;
    async fn arcus_rate_limit(&self) -> Result<Option<arcus::RateLimitSnapshot>> {
        Ok(None)
    }
    async fn arcus_place_alo(
        &self,
        side: OrderSide,
        qty: Decimal,
        price: Decimal,
        client_id: &str,
    ) -> Result<ArcusPlaceSnap>;
    async fn arcus_cancel_by_client_id(&self, client_id: &str) -> CancelRpcOutcome;
    async fn arcus_cancel_by_order_id(&self, order_id: &str) -> CancelRpcOutcome;
    async fn arcus_cancel_all(&self) -> Result<()>;
    async fn arcus_renew_cancel_lease(&self, lease: &mut CancelLease) -> Result<()>;
    async fn arcus_disarm_cancel_lease(&self) -> Result<()>;
    async fn rh_active_orders_count(&self) -> Result<usize>;
    async fn rh_position_and_equity(&self, include_equity: bool) -> Result<RhAccountSnap>;
    async fn rh_place_ioc_hedge(&self, side: OrderSide, qty: f64, limit_price: f64) -> Result<()>;
    fn rh_set_max_worst_case_position(&self, max_pos: f64);
}

struct LiveVenueApi {
    arc_net: ArcusNetwork,
    arc_account: ArcusAccount,
    arc_market: ArcusMarket,
    arc_info: ArcusInfo,
    arc_trading: ArcusTrading,
    lighter_trading: LighterTrading,
    http: reqwest::Client,
    rh_url: &'static str,
    rh_account_idx: i64,
}

impl LiveVenueApi {
    async fn fetch_rh_account_entry(&self) -> Result<RhAccountEntry> {
        let url = format!(
            "{}/api/v1/account?by=index&value={}",
            self.rh_url, self.rh_account_idx
        );
        let resp = self.http.get(url).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            bail!("Lighter-RH /api/v1/account HTTP {}: {}", status, body);
        }
        let parsed: RhAccountsResp = resp.json().await?;
        ensure!(
            parsed.code == 200,
            "Lighter-RH /api/v1/account returned code {}",
            parsed.code
        );
        parsed
            .accounts
            .into_iter()
            .find(|a| a.index == self.rh_account_idx)
            .context("Lighter-RH account missing from /api/v1/account")
    }

    fn classify_cancel_receipt(receipt: arcus::OrderReceipt) -> CancelRpcOutcome {
        // Arcus: a `200` body carries the definitive state (`CANCELED` / `FILLED` /
        // `REJECTED`) as best-effort enrichment. It is kept as evidence, never as a release.
        if receipt.http_status == 200
            && receipt.rejection_reason.is_none()
            && (is_terminal_order_status(&receipt.status)
                || receipt.status.eq_ignore_ascii_case("success"))
        {
            return CancelRpcOutcome::GatewayTerminal {
                status: receipt.status.to_ascii_lowercase(),
            };
        }
        if receipt.http_status == 202 || receipt.status.eq_ignore_ascii_case("ack") {
            return CancelRpcOutcome::Accepted202;
        }
        if receipt
            .rejection_reason
            .as_deref()
            .is_some_and(|r| r.to_ascii_uppercase().contains("ORDER_NOT_FOUND"))
        {
            return CancelRpcOutcome::OrderNotFound;
        }
        CancelRpcOutcome::Uncertain {
            message: receipt.rejection_reason.unwrap_or_else(|| {
                format!("http={} status={}", receipt.http_status, receipt.status)
            }),
        }
    }

    fn classify_cancel_error(err: anyhow::Error) -> CancelRpcOutcome {
        if let Some(retry_after_ms) = classify_rate_limit_error(&err) {
            return CancelRpcOutcome::RateLimited {
                retry_after_ms,
                message: err.to_string(),
            };
        }
        if is_order_not_found_error(&err) {
            return CancelRpcOutcome::OrderNotFound;
        }
        CancelRpcOutcome::Uncertain {
            message: err.to_string(),
        }
    }
}

#[async_trait]
impl CanaryVenueApi for LiveVenueApi {
    fn arcus_account(&self) -> &ArcusAccount {
        &self.arc_account
    }

    fn arcus_market_id(&self) -> u16 {
        self.arc_market.market_id
    }

    fn arcus_ws_url(&self) -> Option<&'static str> {
        Some(ArcusPrivateWsConfig::default_ws_url(self.arc_net))
    }

    async fn arcus_open_orders(&self) -> Result<Vec<ArcusOrderSnap>> {
        // Market-scoped, explicit maximum page: bounds the `floor(items / 50)` charge at 20.
        let window = HistoryWindow {
            limit: Some(ARCUS_LIST_PAGE_LIMIT),
            ..HistoryWindow::default()
        };
        let orders = self
            .arc_info
            .open_orders_scoped(&self.arc_account, &window, Some(self.arc_market.market_id))
            .await?;
        Ok(orders.into_iter().map(ArcusOrderSnap::from_arcus).collect())
    }

    async fn arcus_order(&self, order_id: &str) -> Result<Option<ArcusOrderSnap>> {
        let ord = self.arc_info.order(&self.arc_account, order_id).await?;
        Ok(ord.map(ArcusOrderSnap::from_arcus))
    }

    async fn arcus_order_history(&self, from_us: u64) -> Result<Vec<ArcusOrderSnap>> {
        let window = HistoryWindow {
            from_us: Some(from_us.max(ARCUS_MIN_HISTORY_BOUND_US)),
            to_us: None,
            limit: Some(ARCUS_LIST_PAGE_LIMIT),
        };
        let orders = self
            .arc_info
            .order_history_scoped(
                &self.arc_account,
                &window,
                Some(self.arc_market.market_id),
                &[],
            )
            .await?;
        Ok(orders.into_iter().map(ArcusOrderSnap::from_arcus).collect())
    }

    async fn arcus_fills(&self, window: &HistoryWindow) -> Result<Vec<ArcusFillSnap>> {
        let fills = self
            .arc_info
            .fills_scoped(&self.arc_account, window, Some(self.arc_market.market_id))
            .await?;
        Ok(fills
            .into_iter()
            .map(|f| ArcusFillSnap {
                trade_id: f.trade_id,
                order_id: f.order_id,
                client_id: f.client_id,
                market_id: f.market_id,
                side: match f.side {
                    ArcusSide::Buy => OrderSide::Buy,
                    ArcusSide::Sell => OrderSide::Sell,
                },
                qty: f.size.to_f64().unwrap_or(f64::NAN),
                price: f.price.to_f64().unwrap_or(f64::NAN),
                fee_usd: f.fee.to_f64(),
                created_at_us: f.created_at,
            })
            .collect())
    }

    async fn arcus_positions(&self) -> Result<f64> {
        let positions = self.arc_info.positions(&self.arc_account).await?;
        Ok(positions
            .get(&self.arc_market.market_id)
            .map(|p| p.size.to_f64().unwrap_or(0.0))
            .unwrap_or(0.0))
    }

    async fn arcus_account_equity(&self) -> Result<f64> {
        let summary = self.arc_info.account(&self.arc_account).await?;
        let eq = summary
            .equity
            .to_f64()
            .context("Arcus equity non-convertible")?;
        ensure!(eq.is_finite() && eq > 0.0, "non-positive Arcus equity {eq}");
        Ok(eq)
    }

    async fn arcus_rate_limit(&self) -> Result<Option<arcus::RateLimitSnapshot>> {
        self.arc_info
            .rate_limit(
                self.arc_account.address(),
                u32::from(self.arc_account.index()),
            )
            .await
            .map(Some)
    }

    async fn arcus_place_alo(
        &self,
        side: OrderSide,
        qty: Decimal,
        price: Decimal,
        client_id: &str,
    ) -> Result<ArcusPlaceSnap> {
        let receipt = self
            .arc_trading
            .place_limit(
                &self.arc_market,
                ArcusLimitOrder {
                    side: to_arcus_side(side),
                    quantity: qty,
                    price,
                    time_in_force: ArcusTif::Alo,
                    reduce_only: false,
                    client_id,
                },
            )
            .await?;
        Ok(ArcusPlaceSnap {
            http_status: receipt.http_status,
            status: receipt.status,
            order_id: receipt.order_id,
            rejection_reason: receipt.rejection_reason,
        })
    }

    async fn arcus_cancel_by_client_id(&self, client_id: &str) -> CancelRpcOutcome {
        match self
            .arc_trading
            .cancel_by_client_id(self.arc_market.market_id, client_id)
            .await
        {
            Ok(receipt) => Self::classify_cancel_receipt(receipt),
            Err(err) => Self::classify_cancel_error(err),
        }
    }

    async fn arcus_cancel_by_order_id(&self, order_id: &str) -> CancelRpcOutcome {
        match self
            .arc_trading
            .cancel_by_order_id(self.arc_market.market_id, order_id)
            .await
        {
            Ok(receipt) => Self::classify_cancel_receipt(receipt),
            Err(err) => Self::classify_cancel_error(err),
        }
    }

    async fn arcus_cancel_all(&self) -> Result<()> {
        self.arc_trading
            .cancel_all_confirmed(Some(self.arc_market.market_id))
            .await
    }

    async fn arcus_renew_cancel_lease(&self, lease: &mut CancelLease) -> Result<()> {
        self.arc_trading.renew_cancel_lease(lease).await
    }

    async fn arcus_disarm_cancel_lease(&self) -> Result<()> {
        let _receipt = self
            .arc_trading
            .schedule_cancel(Some(self.arc_market.market_id), None)
            .await?;
        Ok(())
    }

    async fn rh_active_orders_count(&self) -> Result<usize> {
        Ok(self.lighter_trading.get_active_orders().await?.len())
    }

    async fn rh_position_and_equity(&self, include_equity: bool) -> Result<RhAccountSnap> {
        let ev = self.lighter_trading.position_evidence().await?;
        let (equity_usd, account_type) = if include_equity {
            let entry = self.fetch_rh_account_entry().await?;
            (Some(parse_rh_equity(&entry)?), entry.account_type)
        } else {
            (None, None)
        };
        Ok(RhAccountSnap {
            position: ev.position.to_f64().unwrap_or(0.0),
            transaction_time: ev.transaction_time,
            equity_usd,
            account_type,
        })
    }

    async fn rh_place_ioc_hedge(&self, side: OrderSide, qty: f64, limit_price: f64) -> Result<()> {
        self.lighter_trading
            .place_order(LighterOrderParams {
                side: to_lighter_side(side),
                size: qty,
                price: limit_price,
                order_type: LighterOrderType::Ioc,
                reduce_only: false,
            })
            .await?;
        Ok(())
    }

    fn rh_set_max_worst_case_position(&self, max_pos: f64) {
        self.lighter_trading.set_max_worst_case_position(max_pos);
    }
}

#[derive(Debug, Clone)]
struct CanaryLoopOptions {
    fills_min_interval_ms: u64,
    valuation_refresh_interval_ms: u64,
    hedge_verify_initial_delay_ms: Option<u64>,
    hedge_verify_max_attempts: usize,
    hedge_verify_retry_ms: u64,
    max_ticks: Option<u64>,
    private_ws_enabled: bool,
    private_ws_url_override: Option<String>,
}

impl Default for CanaryLoopOptions {
    fn default() -> Self {
        Self {
            fills_min_interval_ms: 1_000,
            valuation_refresh_interval_ms: 60_000,
            hedge_verify_initial_delay_ms: None,
            hedge_verify_max_attempts: 6,
            hedge_verify_retry_ms: 100,
            max_ticks: None,
            private_ws_enabled: true,
            private_ws_url_override: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct PrivateWsRecoveryState {
    healthy: bool,
    seen_orders_snapshot: bool,
    seen_fills_snapshot: bool,
    needs_fill_backfill: bool,
    disconnect_watermark_us: Option<u64>,
    session_fill_floor_us: u64,
    /// Highest `positions` sequence number applied. Arcus documents `orders` and `positions`
    /// as sharing the per-account AccountUpdate counter but does not say whether `userFills`
    /// does, so positions frames are ordered only against earlier positions frames.
    latest_pos_seq: Option<u64>,
    pending_pos_check: Option<(f64, Option<u64>, u64, bool)>,
    position_mismatch_active: bool,
    /// When a mandatory backfill (reconnect barrier or position mismatch) was first deferred
    /// for lack of IP budget. Cleared by a complete backfill.
    backfill_deferred_since_ms: Option<u64>,
}

impl PrivateWsRecoveryState {
    fn new(session_fill_floor_us: u64) -> Self {
        Self {
            session_fill_floor_us,
            ..Self::default()
        }
    }

    /// Track a mandatory backfill attempt. The loop retries a deferred one every tick, so a
    /// deferral lasting `MAX_FILLS_BUDGET_WAIT_MS` means the budget is not recovering: halt.
    fn record_backfill(
        &mut self,
        outcome: FillsPollOutcome,
        now_ms: u64,
        engine: &mut ArcusRhTurnoverEngine,
    ) -> Result<()> {
        if outcome.is_complete() {
            self.backfill_deferred_since_ms = None;
            return Ok(());
        }
        let since = *self.backfill_deferred_since_ms.get_or_insert(now_ms);
        let waited_ms = now_ms.saturating_sub(since);
        if waited_ms > MAX_FILLS_BUDGET_WAIT_MS {
            engine.latch_external_halt();
            bail!("Arcus mandatory fills backfill deferred for {waited_ms} ms without IP budget");
        }
        Ok(())
    }

    fn clear_position_check(&mut self) {
        self.pending_pos_check = None;
        self.position_mismatch_active = false;
        // The deferral clock belongs to whichever mandatory backfill is still pending. With
        // neither pending, a later deferral must start a fresh clock.
        if !self.needs_fill_backfill {
            self.backfill_deferred_since_ms = None;
        }
    }

    fn mark_stream_interrupted(&mut self, watermark_us: u64) {
        self.healthy = false;
        self.seen_orders_snapshot = false;
        self.seen_fills_snapshot = false;
        self.needs_fill_backfill = true;
        self.disconnect_watermark_us.get_or_insert(watermark_us);
    }

    fn try_mark_healthy(&mut self, has_rx: bool) {
        if has_rx
            && !self.needs_fill_backfill
            && self.seen_orders_snapshot
            && self.seen_fills_snapshot
        {
            self.healthy = true;
        }
    }
}

fn signed_ws_position(pos: &ArcusWsPosition) -> f64 {
    let raw = pos.size.to_f64().unwrap_or(0.0);
    if (pos.side.eq_ignore_ascii_case("SHORT") && raw > 0.0)
        || (pos.side.eq_ignore_ascii_case("LONG") && raw < 0.0)
    {
        -raw
    } else {
        raw
    }
}

fn bail_if_rate_limited(
    err: &anyhow::Error,
    ip_bucket: Option<&mut IpReadBucketGuard>,
    rh_budget: Option<&mut LighterStandardBudget>,
    engine: &mut ArcusRhTurnoverEngine,
    now_ms: u64,
    ctx_label: &str,
) -> Result<()> {
    if let Some(retry_after) = classify_rate_limit_error(err) {
        if let Some(bucket) = ip_bucket {
            let _ = bucket.record_rate_limit(now_ms, retry_after);
        }
        if let Some(budget) = rh_budget {
            let _ = budget.record_rate_limit(now_ms, retry_after);
        }
        engine.latch_external_halt();
        bail!("{ctx_label} rate-limited (429/405): {err}");
    }
    Ok(())
}

/// Complete-backfill rounds (1 s apart) allowed for a terminal order whose venue-reported fill
/// has not appeared on `/v1/fills` before the canary fails closed.
const MAX_UNAPPLIED_TERMINAL_FILL_ROUNDS: u32 = 10;

/// Maximum rows per Arcus list page (`limit` max of `/v1/fills`, `/v1/orders`, `/v1/openOrders`).
const ARCUS_LIST_PAGE_LIMIT: u16 = 1_000;
const _: () = assert!(ARCUS_LIST_PAGE_LIMIT as usize == ARCUS_LIST_PAGE_MAX_ROWS);
/// Arcus rejects `from`/`to` below `1e14` microseconds with a 400.
const ARCUS_MIN_HISTORY_BOUND_US: u64 = 100_000_000_000_000;

/// Rows per `/v1/fills` page: the documented maximum. With the `market` filter only this
/// market's fills count. One full page costs `20 + floor(1000 / 20) = 70`, against `20 * 22 = 440`
/// for the same 1,000 rows as twenty 50-row pages.
const FILLS_PAGE_LIMIT: u16 = ARCUS_LIST_PAGE_LIMIT;
/// Pages read per backfill before the window counts as structurally too large (2,000 rows).
const FILLS_MAX_PAGES: u32 = 2;
/// Worst-case IP weight of one fills page: base `20` plus the `floor(rows / 20)` post-flight
/// charge on a full page (<https://docs.arcus.xyz/api-reference/rate-limits.md>).
const FILLS_PAGE_MAX_WEIGHT: u32 =
    ARCUS_IP_WEIGHT_FILLS_BASE + arcus_fills_post_flight_weight(FILLS_PAGE_LIMIT as usize);
/// Worst-case IP weight of one complete backfill: every page full.
const FILLS_BACKFILL_MAX_WEIGHT: u32 = FILLS_MAX_PAGES * FILLS_PAGE_MAX_WEIGHT;
const _: () = assert!(FILLS_PAGE_MAX_WEIGHT == 70);
const _: () = assert!(FILLS_BACKFILL_MAX_WEIGHT == 140);
/// Longest wait for the IP bucket to fund a mandatory backfill before failing closed.
const MAX_FILLS_BUDGET_WAIT_MS: u64 = 30_000;

/// Result of a `/v1/fills` backfill attempt.
///
/// A poll starts only when the IP bucket holds `FILLS_BACKFILL_MAX_WEIGHT`, so a poll that
/// runs always reads its whole window: `Complete` proves that every fill since the requested
/// watermark has been applied. `Deferred` means it did not run (interval not elapsed, or not
/// enough budget yet) and changed nothing. A window larger than `FILLS_MAX_PAGES` pages, or a
/// cursor that cannot advance, is an error that halts the canary: no retry can complete it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FillsPollOutcome {
    Deferred,
    Complete,
}

impl FillsPollOutcome {
    fn is_complete(self) -> bool {
        self == Self::Complete
    }
}

/// Run a complete `/v1/fills` backfill on a path that must not continue without one
/// (CancelLease recovery, clean shutdown). Waits in-process for the IP bucket to fund the
/// whole window, and fails closed if that takes longer than `MAX_FILLS_BUDGET_WAIT_MS`.
#[allow(clippy::too_many_arguments)]
async fn mandatory_fills_backfill(
    api: &dyn CanaryVenueApi,
    ip_bucket: &mut IpReadBucketGuard,
    engine: &mut ArcusRhTurnoverEngine,
    oms: &mut ArcusMakerOms,
    journal: &mut ExecutionJournal,
    seen_trade_ids: &mut HashSet<String>,
    last_fill_ts_us: &mut u64,
    last_fills_poll_ms: &mut u64,
    ctx_label: &str,
) -> Result<()> {
    let start_ms = unix_ms()?;
    let Some(wait_ms) = ip_bucket.ms_until_acquirable(start_ms, FILLS_BACKFILL_MAX_WEIGHT) else {
        engine.latch_external_halt();
        bail!("{ctx_label}: Arcus IP read bucket cannot fund a fills backfill");
    };
    if wait_ms > MAX_FILLS_BUDGET_WAIT_MS {
        engine.latch_external_halt();
        bail!("{ctx_label}: Arcus IP read bucket needs {wait_ms} ms to fund a fills backfill");
    }
    if wait_ms > 0 {
        tracing::warn!(
            wait_ms,
            "{ctx_label}: waiting for IP read budget before fills backfill"
        );
        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
    }
    let outcome = poll_arcus_fills_paginated(
        api,
        ip_bucket,
        engine,
        oms,
        journal,
        seen_trade_ids,
        last_fill_ts_us,
        last_fills_poll_ms,
        unix_ms()?,
        true,
        0,
        None,
    )
    .await?;
    if !outcome.is_complete() {
        engine.latch_external_halt();
        bail!("{ctx_label}: Arcus fills backfill still unfunded after waiting {wait_ms} ms");
    }
    Ok(())
}

/// Non-blocking 60 s cost-breaker evaluation for the hot loop.
/// Never sleeps waiting for IP budget and defers immediately while a hedge is pending.
#[allow(clippy::too_many_arguments)]
async fn try_nonblocking_cost_breaker_eval(
    api: &dyn CanaryVenueApi,
    ip_bucket: &mut IpReadBucketGuard,
    engine: &mut ArcusRhTurnoverEngine,
    oms: &mut ArcusMakerOms,
    journal: &mut ExecutionJournal,
    seen_trade_ids: &mut HashSet<String>,
    last_fill_ts_us: &mut u64,
    last_fills_poll_ms: &mut u64,
    last_cost_breaker_eval_ms: &mut u64,
    loop_now_ms: u64,
) -> Result<bool> {
    if engine.pending_hedge_net_qty().abs() > 1e-12 {
        return Ok(false);
    }
    let polled = poll_arcus_fills_paginated(
        api,
        ip_bucket,
        engine,
        oms,
        journal,
        seen_trade_ids,
        last_fill_ts_us,
        last_fills_poll_ms,
        loop_now_ms,
        true,
        0,
        None,
    )
    .await?;
    if !polled.is_complete() {
        return Ok(false);
    }
    let eval_now = unix_ms()?;
    let arc_vol = engine.metrics().arcus_volume_usd;
    let arc_fees = engine.arcus_fees_usd();
    // Arcus fills are exchange-reconciled; Lighter-RH uses configured fee rate (`None`).
    engine.evaluate_reconciled_cost_breaker_with_rh(eval_now, arc_vol, arc_fees, None)?;
    *last_cost_breaker_eval_ms = eval_now;
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
async fn poll_arcus_fills_paginated(
    api: &dyn CanaryVenueApi,
    ip_bucket: &mut IpReadBucketGuard,
    engine: &mut ArcusRhTurnoverEngine,
    oms: &mut ArcusMakerOms,
    journal: &mut ExecutionJournal,
    seen_trade_ids: &mut HashSet<String>,
    last_fill_ts_us: &mut u64,
    last_fills_poll_ms: &mut u64,
    now_ms: u64,
    force_poll: bool,
    min_interval_ms: u64,
    from_us_override: Option<u64>,
) -> Result<FillsPollOutcome> {
    if !force_poll && now_ms.saturating_sub(*last_fills_poll_ms) < min_interval_ms {
        return Ok(FillsPollOutcome::Deferred);
    }
    if ip_bucket.is_halted() {
        engine.latch_external_halt();
        bail!("Arcus IP read bucket halted");
    }
    // Start only with budget for the whole window, so a started poll never stops part way.
    // Pages are charged through `consume_post_flight`, which may briefly run the local mirror
    // negative like the venue's own bucket.
    match ip_bucket.ms_until_acquirable(now_ms, FILLS_BACKFILL_MAX_WEIGHT) {
        Some(0) => {}
        Some(_) => return Ok(FillsPollOutcome::Deferred),
        None => {
            engine.latch_external_halt();
            bail!(
                "Arcus IP read bucket capacity {} cannot fund a {FILLS_BACKFILL_MAX_WEIGHT}-weight fills backfill",
                ip_bucket.capacity()
            );
        }
    }
    *last_fills_poll_ms = now_ms;

    let base_from_us = from_us_override.unwrap_or(*last_fill_ts_us);
    let from_us = base_from_us.saturating_sub(1_000_000);
    // `/v1/fills` is newest-first with inclusive `from`/`to`; each page's oldest `createdAt`
    // bounds the next page. Boundary rows repeat and are deduplicated by trade id.
    let mut cursor_to_us: Option<u64> = None;
    let mut collected = Vec::new();
    let mut page_seen_ids: HashSet<String> = HashSet::new();
    let mut complete = false;

    for _ in 0..FILLS_MAX_PAGES {
        let win = HistoryWindow {
            from_us: Some(from_us),
            to_us: cursor_to_us,
            limit: Some(FILLS_PAGE_LIMIT),
        };
        let page = match api.arcus_fills(&win).await {
            Ok(p) => {
                ip_bucket.record_success();
                ip_bucket.consume_post_flight(
                    now_ms,
                    ARCUS_IP_WEIGHT_FILLS_BASE + arcus_fills_post_flight_weight(p.len()),
                );
                p
            }
            Err(err) => {
                bail_if_rate_limited(
                    &err,
                    Some(ip_bucket),
                    None,
                    engine,
                    unix_ms().unwrap_or(now_ms),
                    "Arcus /v1/fills",
                )?;
                return Err(err);
            }
        };
        let page_len = page.len();
        let mut min_ts = u64::MAX;
        for f in page {
            min_ts = min_ts.min(f.created_at_us);
            if page_seen_ids.insert(fill_dedup_key(&f)) {
                collected.push(f);
            }
        }
        // Only a short page ends the window. `from` is inclusive, so no row can sit below it
        // and a full page never proves the window's end. A full page of known trade IDs does
        // not end it either: the WS `userFills` snapshot covers the newest fills, so older
        // outage fills can still sit on later pages.
        if page_len < usize::from(FILLS_PAGE_LIMIT) {
            complete = true;
            break;
        }
        // Arcus documents `to` as inclusive, so `to = min_ts` would already re-read the boundary
        // microsecond. `min_ts + 1` also keeps it under an exclusive `to`; the extra overlap is
        // deduplicated by trade id. A cursor that cannot move means a page or more of fills sits
        // in one or two microseconds, which no retry can page through.
        let next_to = min_ts.saturating_add(1);
        if cursor_to_us.is_some_and(|prev| next_to >= prev) {
            engine.latch_external_halt();
            bail!(
                "Arcus /v1/fills cursor cannot advance: {FILLS_PAGE_LIMIT}+ fills at createdAt {min_ts}"
            );
        }
        cursor_to_us = Some(next_to);
    }
    if !complete {
        engine.latch_external_halt();
        bail!(
            "Arcus /v1/fills window from {from_us} exceeds {FILLS_MAX_PAGES} pages of {FILLS_PAGE_LIMIT}"
        );
    }

    collected.sort_by(|a, b| {
        a.created_at_us
            .cmp(&b.created_at_us)
            .then_with(|| a.trade_id.cmp(&b.trade_id))
    });

    let market_id = api.arcus_market_id();
    for fill in collected {
        *last_fill_ts_us = (*last_fill_ts_us).max(fill.created_at_us);
        apply_arcus_fill(market_id, &fill, engine, oms, journal, seen_trade_ids)?;
    }
    Ok(FillsPollOutcome::Complete)
}

fn apply_arcus_fill(
    target_market_id: u16,
    fill: &ArcusFillSnap,
    engine: &mut ArcusRhTurnoverEngine,
    oms: &mut ArcusMakerOms,
    journal: &mut ExecutionJournal,
    seen_trade_ids: &mut HashSet<String>,
) -> Result<()> {
    if fill.market_id != target_market_id {
        return Ok(());
    }
    // A fill that cannot be parsed is exposure the engine cannot account for: fail closed.
    // It is checked before the dedup insert so it is never marked seen without being applied.
    if !(fill.qty.is_finite() && fill.qty > 0.0 && fill.price.is_finite() && fill.price > 0.0) {
        engine.latch_external_halt();
        bail!(
            "Arcus fill {} on order {} has unusable size/price ({}, {})",
            fill.trade_id,
            fill.order_id,
            fill.qty,
            fill.price
        );
    }
    let trade_key = fill_dedup_key(fill);
    if seen_trade_ids.contains(&trade_key) {
        return Ok(());
    }
    seen_trade_ids.insert(trade_key.clone());
    let now_ms = unix_ms()?;
    let matched_seq =
        match oms.lookup_order_identity(fill.client_id.as_deref(), Some(fill.order_id.as_str())) {
            OrderIdentityLookup::Matched(seq) => Some(seq),
            OrderIdentityLookup::NotFound => None,
            OrderIdentityLookup::Conflict {
                by_client_id,
                by_order_id,
            } => {
                oms.mark_identity_conflict(by_client_id, by_order_id);
                None
            }
            OrderIdentityLookup::RetiredConflict { by_client_id } => {
                oms.mark_reconcile_conflict(by_client_id);
                None
            }
        };
    engine.on_passive_fill_with_actual_fee(
        now_ms,
        fill.side,
        matched_seq,
        fill.qty,
        fill.price,
        fill.fee_usd,
    )?;
    // The tracker dedups the same key again in its `UnifiedOms`; this set stays the gate
    // for the engine, which has no dedup of its own.
    if let Some(released) = oms.on_trade_fill_observed(
        &trade_key,
        fill.client_id.as_deref(),
        Some(fill.order_id.as_str()),
        fill.qty,
    ) {
        // A full fill already emptied the engine slot; a fill that completes the reported
        // quantity of a terminal (canceled) order releases its unfilled remainder here.
        let status = released
            .terminal_status
            .clone()
            .unwrap_or_else(|| "filled".to_owned());
        release_order(&released, &status, fill.price, engine, journal)?;
    }
    Ok(())
}

/// Dedup key for an Arcus fill: `(marketId, orderId, tradeId)`.
///
/// Arcus documents `tradeId` as a "unique trade identifier" (`get-fills.md`) but not whether
/// it is unique per account side. Self-trade prevention rejects an order that would match the
/// account's own resting order (`SELF_TRADE`), so both sides of one trade should never reach
/// this account; keying on the order as well keeps both sides distinct if that ever changes.
fn fill_dedup_key(fill: &ArcusFillSnap) -> String {
    format!("{}:{}:{}", fill.market_id, fill.order_id, fill.trade_id)
}

#[allow(clippy::too_many_arguments)]
fn handle_cancel_rpc_outcome(
    order_seq: u64,
    outcome: CancelRpcOutcome,
    ip_bucket: Option<&mut IpReadBucketGuard>,
    arcus_budget: Option<&mut ArcusThreePoolBudget>,
    engine: &mut ArcusRhTurnoverEngine,
    oms: &mut ArcusMakerOms,
    ctx_label: &str,
) -> Result<()> {
    let rate_limit_hit = match outcome {
        CancelRpcOutcome::RateLimited {
            retry_after_ms,
            ref message,
        } => Some((retry_after_ms, message.clone())),
        CancelRpcOutcome::Uncertain { ref message } => {
            let lower = message.to_ascii_lowercase();
            if lower.contains("429")
                || lower.contains("rate limit")
                || lower.contains("rate-limit")
                || lower.contains("rate_limit")
            {
                Some((parse_retry_after_ms(message), message.clone()))
            } else {
                None
            }
        }
        _ => None,
    };
    let now_ms = unix_ms()?;
    if let Some((retry_after, message)) = rate_limit_hit {
        if let Some(bucket) = ip_bucket {
            let _ = bucket.record_rate_limit(now_ms, retry_after);
        }
        if let Some(budget) = arcus_budget {
            let _ = budget.ip_read.record_rate_limit(now_ms, retry_after);
            let _ = budget.record_write_rate_limit(now_ms, retry_after);
        }
        engine.latch_external_halt();
        bail!("{ctx_label} rate-limited: {message}");
    }
    // A cancel response never releases the order (see `CancelRpcOutcome`); it can only add
    // fill evidence. Release comes from the WS terminal update or REST reconciliation.
    oms.on_cancel_response(order_seq, &outcome, now_ms);
    Ok(())
}

/// Journal a released maker order and drop its engine slot reservation. `avg_px` is the
/// price recorded with the terminal intent (the last fill price on the fill path, the order's
/// limit price otherwise).
fn release_order(
    released: &TrackedMakerOrder,
    status: &str,
    avg_px: f64,
    engine: &mut ArcusRhTurnoverEngine,
    journal: &mut ExecutionJournal,
) -> Result<()> {
    let m = engine.metrics();
    journal.append(&turnover_intent_terminal_record(
        &released.intent_id,
        released.order_id.clone(),
        status,
        released.applied_fill_qty(),
        avg_px,
        m.arc_confirmed_pos,
        m.rh_confirmed_pos,
        unix_ms()?,
    )?)?;
    engine.on_cancel_ack(unix_ms()?, released.side, Some(released.order_seq))
}

#[allow(clippy::too_many_arguments)]
async fn apply_ws_order_update(
    api: &dyn CanaryVenueApi,
    arcus_budget: &mut ArcusThreePoolBudget,
    engine: &mut ArcusRhTurnoverEngine,
    oms: &mut ArcusMakerOms,
    journal: &mut ExecutionJournal,
    ord: &aleph_tx::exchanges::arcus::private_ws::ArcusWsOrder,
    now_ms: u64,
    from_recent_closed: bool,
) -> Result<()> {
    if ord.market_id != api.arcus_market_id() {
        return Ok(());
    }
    let up = ord.status.to_ascii_uppercase();
    if matches!(up.as_str(), "OPEN" | "PARTIALLY_FILLED" | "PENDING" | "NEW") {
        if let Some((seq, needs_cancel)) =
            oms.mark_open(ord.client_id.as_deref(), Some(ord.order_id.as_str()))
            && needs_cancel
        {
            arcus_budget.record_cancel_order();
            let outcome = api.arcus_cancel_by_order_id(&ord.order_id).await;
            handle_cancel_rpc_outcome(
                seq,
                outcome,
                None,
                Some(arcus_budget),
                engine,
                oms,
                "Arcus WS cancel retry",
            )?;
        }
        return Ok(());
    }
    // Never treat intermediate `MODIFY_CANCELED` as terminal (§3.3).
    if ord.cancel_reason.as_deref() == Some("MODIFY_CANCELED") || !is_terminal_order_status(&up) {
        return Ok(());
    }
    let seq = match oms.lookup_order_identity(ord.client_id.as_deref(), Some(ord.order_id.as_str()))
    {
        OrderIdentityLookup::Matched(seq) => seq,
        OrderIdentityLookup::NotFound => return Ok(()),
        OrderIdentityLookup::Conflict {
            by_client_id,
            by_order_id,
        } => {
            oms.mark_identity_conflict(by_client_id, by_order_id);
            return Ok(());
        }
        OrderIdentityLookup::RetiredConflict { by_client_id } => {
            oms.mark_reconcile_conflict(by_client_id);
            return Ok(());
        }
    };
    oms.set_order_id(seq, &ord.order_id);
    // `recentClosedOrders` replays history whose fills may predate the session watermark, so
    // reconcile it immediately (`0`).
    let evidence_ms = if from_recent_closed { 0 } else { now_ms };
    let filled_qty = arcus_filled_qty(ord.original_size, ord.remaining_size);
    if let Some(released) = oms.on_venue_terminal(seq, &up, filled_qty, evidence_ms) {
        release_order(
            &released,
            &up.to_ascii_lowercase(),
            released.price,
            engine,
            journal,
        )?;
    }
    Ok(())
}

/// Build the shared pre-trade admission input for one Arcus maker placement.
///
/// The projected exposure is the Arcus worst case after this order fills: confirmed position
/// plus every reserved slot on the order's side (the engine has already reserved this order's
/// slot), valued at the order price, so it is checked against `max_inventory_usd`. A private
/// WS recovery barrier puts the pipeline in reduce-only mode until it clears; a reducing order
/// is an exempt intent and is always admitted here (the caller's lease and IP-budget gates
/// still apply to it).
#[allow(clippy::too_many_arguments)]
fn pretrade_risk_input(
    is_reducing: bool,
    engine: &ArcusRhTurnoverEngine,
    side: OrderSide,
    price: f64,
    since_start: Duration,
    daily_loss_breached: bool,
    dms_valid: bool,
    rate_budget_allowed: bool,
    ws_recovery_active: bool,
    pipeline: &mut PreTradeRiskPipeline,
) -> RiskCheckInput {
    if ws_recovery_active {
        pipeline.set_defensive_mode(DefensiveMode::ReduceOnly);
    } else if pipeline.defensive_mode() == DefensiveMode::ReduceOnly {
        pipeline.reset_defensive_mode_if_unfaulted(DefensiveMode::Normal);
    }
    let (worst_long, worst_short) = engine.arc_worst_case_bounds();
    let worst_base = match side {
        OrderSide::Buy => worst_long.abs(),
        OrderSide::Sell => worst_short.abs(),
    };
    RiskCheckInput {
        intent: if is_reducing {
            ExecutionIntentKind::ReduceOnlyExit
        } else {
            ExecutionIntentKind::RiskIncreasingEntry
        },
        monotonic_ns: MonotonicNs(u64::try_from(since_start.as_nanos()).unwrap_or(u64::MAX)),
        projected_exposure_usd: worst_base * price,
        daily_loss_breached,
        dms_valid,
        rate_budget_allowed,
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_private_ws_event(
    event: PrivateWsEvent,
    api: &dyn CanaryVenueApi,
    arcus_budget: &mut ArcusThreePoolBudget,
    engine: &mut ArcusRhTurnoverEngine,
    oms: &mut ArcusMakerOms,
    journal: &mut ExecutionJournal,
    seen_trade_ids: &mut HashSet<String>,
    last_fill_ts_us: &mut u64,
    ws_state: &mut PrivateWsRecoveryState,
    now_ms: u64,
    max_skew_us: u64,
) -> Result<()> {
    let target_market_id = api.arcus_market_id();
    match event {
        PrivateWsEvent::Connected { connection_epoch } => {
            if connection_epoch > 1 {
                ws_state.mark_stream_interrupted(*last_fill_ts_us);
            }
        }
        PrivateWsEvent::GracefulReconnect { .. } | PrivateWsEvent::StreamLost { .. } => {
            ws_state.mark_stream_interrupted(*last_fill_ts_us);
        }
        PrivateWsEvent::OrdersSnapshot {
            open_orders,
            recent_closed_orders,
            ..
        }
        | PrivateWsEvent::OrdersReconciled {
            open_orders,
            recent_closed_orders,
            ..
        } => {
            // Keep openOrders and recentClosedOrders strictly separated (§2.2B).
            for ord in open_orders {
                apply_ws_order_update(api, arcus_budget, engine, oms, journal, &ord, now_ms, false)
                    .await?;
            }
            for ord in recent_closed_orders {
                let up = ord.status.to_ascii_uppercase();
                if up == "FILLED" {
                    match oms.lookup_order_identity(
                        ord.client_id.as_deref(),
                        Some(ord.order_id.as_str()),
                    ) {
                        OrderIdentityLookup::Matched(_) => {
                            apply_ws_order_update(
                                api,
                                arcus_budget,
                                engine,
                                oms,
                                journal,
                                &ord,
                                now_ms,
                                true,
                            )
                            .await?;
                            ws_state.needs_fill_backfill = true;
                            let closed_floor = ord
                                .created_at
                                .or(ord.updated_at)
                                .map_or(*last_fill_ts_us, |ts| ts.saturating_sub(max_skew_us));
                            ws_state.disconnect_watermark_us = Some(
                                ws_state
                                    .disconnect_watermark_us
                                    .map_or(closed_floor, |prev| prev.min(closed_floor)),
                            );
                        }
                        OrderIdentityLookup::Conflict {
                            by_client_id,
                            by_order_id,
                        } => {
                            oms.mark_identity_conflict(by_client_id, by_order_id);
                            ws_state.needs_fill_backfill = true;
                        }
                        OrderIdentityLookup::RetiredConflict { by_client_id } => {
                            oms.mark_reconcile_conflict(by_client_id);
                            ws_state.needs_fill_backfill = true;
                        }
                        OrderIdentityLookup::NotFound => {}
                    }
                } else if is_terminal_order_status(&up) {
                    apply_ws_order_update(
                        api,
                        arcus_budget,
                        engine,
                        oms,
                        journal,
                        &ord,
                        now_ms,
                        true,
                    )
                    .await?;
                }
            }
            ws_state.seen_orders_snapshot = true;
            ws_state.try_mark_healthy(true);
        }
        PrivateWsEvent::OrderUpdates { orders, .. } => {
            for ord in orders {
                apply_ws_order_update(api, arcus_budget, engine, oms, journal, &ord, now_ms, false)
                    .await?;
            }
        }
        PrivateWsEvent::FillsSnapshot { mut fills, .. } => {
            fills.sort_by(|a, b| {
                a.created_at
                    .cmp(&b.created_at)
                    .then_with(|| a.trade_id.cmp(&b.trade_id))
            });
            for f in fills {
                if f.created_at < ws_state.session_fill_floor_us {
                    continue;
                }
                *last_fill_ts_us = (*last_fill_ts_us).max(f.created_at);
                let snap = ArcusFillSnap {
                    trade_id: f.trade_id,
                    order_id: f.order_id,
                    client_id: f.client_id,
                    market_id: f.market_id,
                    side: match f.side {
                        PrivateOrderSide::Buy => OrderSide::Buy,
                        PrivateOrderSide::Sell => OrderSide::Sell,
                    },
                    qty: f.size.to_f64().unwrap_or(f64::NAN),
                    price: f.price.to_f64().unwrap_or(f64::NAN),
                    fee_usd: f.fee.to_f64(),
                    created_at_us: f.created_at,
                };
                apply_arcus_fill(
                    target_market_id,
                    &snap,
                    engine,
                    oms,
                    journal,
                    seen_trade_ids,
                )?;
            }
            ws_state.seen_fills_snapshot = true;
            ws_state.try_mark_healthy(true);
        }
        PrivateWsEvent::FillUpdates { mut fills, .. } => {
            fills.sort_by(|a, b| {
                a.created_at
                    .cmp(&b.created_at)
                    .then_with(|| a.trade_id.cmp(&b.trade_id))
            });
            for f in fills {
                *last_fill_ts_us = (*last_fill_ts_us).max(f.created_at);
                let snap = ArcusFillSnap {
                    trade_id: f.trade_id,
                    order_id: f.order_id,
                    client_id: f.client_id,
                    market_id: f.market_id,
                    side: match f.side {
                        PrivateOrderSide::Buy => OrderSide::Buy,
                        PrivateOrderSide::Sell => OrderSide::Sell,
                    },
                    qty: f.size.to_f64().unwrap_or(f64::NAN),
                    price: f.price.to_f64().unwrap_or(f64::NAN),
                    fee_usd: f.fee.to_f64(),
                    created_at_us: f.created_at,
                };
                apply_arcus_fill(
                    target_market_id,
                    &snap,
                    engine,
                    oms,
                    journal,
                    seen_trade_ids,
                )?;
            }
        }
        PrivateWsEvent::PositionsUpdate {
            is_snapshot,
            positions,
            sequence_number,
        } => {
            let venue_pos = if is_snapshot {
                Some(
                    positions
                        .iter()
                        .find(|p| p.market_id == target_market_id)
                        .map(signed_ws_position)
                        .unwrap_or(0.0),
                )
            } else {
                positions
                    .iter()
                    .find(|p| p.market_id == target_market_id)
                    .map(signed_ws_position)
            };
            if let Some(vp) = venue_pos {
                // A frame that lags fills already applied still mismatches here; the check below
                // then backfills fills and confirms with REST `/v1/positions` before halting.
                let is_stale_seq = sequence_number
                    .zip(ws_state.latest_pos_seq)
                    .is_some_and(|(pseq, prev)| pseq < prev);
                if !is_stale_seq {
                    if let Some(seq) = sequence_number {
                        ws_state.latest_pos_seq =
                            Some(ws_state.latest_pos_seq.map_or(seq, |p| p.max(seq)));
                    }
                    ws_state.pending_pos_check = Some((vp, sequence_number, now_ms, is_snapshot));
                }
            }
        }
        PrivateWsEvent::ReconciliationRequested { .. }
        | PrivateWsEvent::AccountSnapshot(_)
        | PrivateWsEvent::AccountNoActivity { .. } => {}
    }
    Ok(())
}

/// Worst-case IP weight of one reconcile round for `due_orders` orders: a full market-scoped
/// `/v1/openOrders` page (`20 + floor(1000 / 50)`), one `/v1/order/{id}` per order, one full
/// `/v1/orders` history page (`20 + floor(1000 / 20)`), and a complete `/v1/fills` backfill.
/// Every term is bounded by the documented 1,000-row page cap, so a round admitted with this
/// weight cannot run out of budget before its backfill.
fn reconcile_round_weight(due_orders: usize) -> u32 {
    let lookups =
        ARCUS_IP_WEIGHT_ORDER.saturating_mul(u32::try_from(due_orders).unwrap_or(u32::MAX));
    ARCUS_IP_WEIGHT_OPEN_ORDERS_MAX
        .saturating_add(lookups)
        .saturating_add(ARCUS_IP_WEIGHT_ORDERS_MAX)
        .saturating_add(FILLS_BACKFILL_MAX_WEIGHT)
}

/// Fail closed once an order has gone `MAX_UNRESOLVED_EVIDENCE_ROUNDS` reconcile rounds
/// without authoritative evidence. Its reservation is kept either way.
fn record_unresolved_or_halt(
    oms: &mut ArcusMakerOms,
    engine: &mut ArcusRhTurnoverEngine,
    seq: u64,
    reason: &str,
    now_ms: u64,
) -> Result<()> {
    let rounds = oms.record_unresolved_round(seq, now_ms);
    if rounds >= MAX_UNRESOLVED_EVIDENCE_ROUNDS {
        let client_id = oms
            .get(seq)
            .map(|o| o.client_id.clone())
            .unwrap_or_default();
        engine.latch_external_halt();
        bail!(
            "Arcus order {client_id} unresolved without authoritative evidence after {rounds} reconcile rounds: {reason}"
        );
    }
    Ok(())
}

/// Reconcile maker orders that are due for REST verification.
///
/// Phase 1 classifies each due order from `/v1/openOrders` and `/v1/order/{id}`. An order that
/// is absent from `/v1/openOrders` without a terminal `/v1/order/{id}` record (404, or no
/// `order_id` after an uncertain placement) is looked up in `/v1/orders` by `clientId` /
/// `orderId`: absence and a 404 are not terminal evidence, so only a terminal history row (or a
/// WS terminal update) can release it, and an order with no evidence fails closed after
/// `MAX_UNRESOLVED_EVIDENCE_ROUNDS`. Phase 2 runs when any order is terminal: one complete
/// `/v1/fills` backfill that starts after every lookup, so a fill that landed before the
/// terminal evidence is applied before the release decision.
#[allow(clippy::too_many_arguments)]
async fn reconcile_pending_maker_orders(
    api: &dyn CanaryVenueApi,
    ip_bucket: &mut IpReadBucketGuard,
    engine: &mut ArcusRhTurnoverEngine,
    oms: &mut ArcusMakerOms,
    journal: &mut ExecutionJournal,
    seen_trade_ids: &mut HashSet<String>,
    last_fill_ts_us: &mut u64,
    last_fills_poll_ms: &mut u64,
    private_ws_healthy: bool,
    now_ms: u64,
    max_skew_us: u64,
) -> Result<()> {
    let due_seqs = oms.due_reconcile_seqs(now_ms, private_ws_healthy);
    if due_seqs.is_empty() {
        return Ok(());
    }
    if ip_bucket.is_halted() {
        engine.latch_external_halt();
        bail!("Arcus IP read bucket halted");
    }
    // Spend nothing unless the bucket funds the whole worst-case round. A partly funded round
    // would drain the bucket on lookups every retry and never reach the backfill.
    let round_weight = reconcile_round_weight(due_seqs.len());
    match ip_bucket.ms_until_acquirable(now_ms, round_weight) {
        Some(0) => {}
        Some(_) => {
            for seq in due_seqs {
                let waited_ms = oms.defer_for_budget(seq, now_ms);
                if waited_ms > MAX_FILLS_BUDGET_WAIT_MS {
                    engine.latch_external_halt();
                    bail!(
                        "Arcus order reconciliation deferred for {waited_ms} ms without IP budget"
                    );
                }
            }
            return Ok(());
        }
        None => {
            engine.latch_external_halt();
            bail!(
                "Arcus IP read bucket capacity {} cannot fund a {round_weight}-weight reconcile round",
                ip_bucket.capacity()
            );
        }
    }
    // Admitted by the round check above (same clock, no work in between).
    ensure!(
        ip_bucket
            .try_acquire(now_ms, ARCUS_IP_WEIGHT_OPEN_ORDERS_BASE)
            .is_allowed(),
        "Arcus IP read bucket refused openOrders inside a funded reconcile round"
    );
    let open_orders = match api.arcus_open_orders().await {
        Ok(v) => {
            ip_bucket.record_success();
            ip_bucket.consume_post_flight(now_ms, arcus_open_orders_post_flight_weight(v.len()));
            v
        }
        Err(err) => {
            bail_if_rate_limited(
                &err,
                Some(ip_bucket),
                None,
                engine,
                unix_ms().unwrap_or(now_ms),
                "Arcus /v1/openOrders",
            )?;
            return Err(err);
        }
    };

    // Phase 1: classify every due order.
    let mut terminal: Vec<(u64, String, Option<f64>)> = Vec::new();
    let mut needs_history: Vec<u64> = Vec::new();
    for &seq in &due_seqs {
        let Some(client_id) = oms.get(seq).map(|o| o.client_id.clone()) else {
            continue;
        };
        let order_id = oms.get(seq).and_then(|o| o.order_id.clone());
        let open_match = open_orders.iter().find(|o| {
            o.client_id.as_deref() == Some(client_id.as_str())
                || (order_id.as_deref() == Some(o.order_id.as_str())
                    && o.client_id
                        .as_deref()
                        .is_none_or(|cid| cid == client_id.as_str()))
        });
        if let Some(m) = open_match {
            oms.set_order_id(seq, &m.order_id);
        }
        let order_id = oms.get(seq).and_then(|o| o.order_id.clone());
        let direct_snap = match order_id.as_deref() {
            Some(oid)
                if ip_bucket
                    .try_acquire(now_ms, ARCUS_IP_WEIGHT_ORDER)
                    .is_allowed() =>
            {
                match api.arcus_order(oid).await {
                    Ok(v) => {
                        ip_bucket.record_success();
                        Some(v.map(|s| s.to_venue_snapshot()))
                    }
                    Err(err) => {
                        bail_if_rate_limited(
                            &err,
                            Some(ip_bucket),
                            None,
                            engine,
                            unix_ms().unwrap_or(now_ms),
                            "Arcus /v1/order",
                        )?;
                        return Err(err);
                    }
                }
            }
            _ => None,
        };
        let direct = match &direct_snap {
            None => DirectLookup::Skipped,
            Some(None) => DirectLookup::NotFound,
            Some(Some(snap)) => DirectLookup::Found(snap),
        };
        let action = oms.evaluate_reconciliation(seq, direct, open_match.is_some());
        apply_reconcile_action(
            api,
            ip_bucket,
            engine,
            oms,
            seq,
            &client_id,
            order_id.as_deref(),
            action,
            now_ms,
            &mut terminal,
            &mut needs_history,
        )
        .await?;
    }

    // Phase 1b: one `/v1/orders` page for every order without other evidence, read back to the
    // earliest creation time (history filters on `updatedAt`, which is never before creation).
    if !needs_history.is_empty() {
        let from_us = needs_history
            .iter()
            .filter_map(|seq| oms.get(*seq))
            .map(|o| {
                o.created_at_ms
                    .saturating_mul(1_000)
                    .saturating_sub(max_skew_us)
            })
            .min()
            .unwrap_or(0);
        ensure!(
            ip_bucket
                .try_acquire(now_ms, ARCUS_IP_WEIGHT_ORDERS_BASE)
                .is_allowed(),
            "Arcus IP read bucket refused /v1/orders inside a funded reconcile round"
        );
        let history = match api.arcus_order_history(from_us).await {
            Ok(v) => {
                ip_bucket.record_success();
                ip_bucket.consume_post_flight(now_ms, arcus_orders_post_flight_weight(v.len()));
                v
            }
            Err(err) => {
                bail_if_rate_limited(
                    &err,
                    Some(ip_bucket),
                    None,
                    engine,
                    unix_ms().unwrap_or(now_ms),
                    "Arcus /v1/orders",
                )?;
                return Err(err);
            }
        };
        for seq in std::mem::take(&mut needs_history) {
            let Some((client_id, order_id)) = oms
                .get(seq)
                .map(|o| (o.client_id.clone(), o.order_id.clone()))
            else {
                continue;
            };
            let row = history.iter().find(|h| {
                h.client_id.as_deref() == Some(client_id.as_str())
                    || (order_id.as_deref() == Some(h.order_id.as_str())
                        && h.client_id
                            .as_deref()
                            .is_none_or(|cid| cid == client_id.as_str()))
            });
            if let Some(r) = row {
                oms.set_order_id(seq, &r.order_id);
            }
            let snap = row.map(ArcusOrderSnap::to_venue_snapshot);
            let lookup = match &snap {
                Some(v) => HistoryLookup::Found(v),
                None => HistoryLookup::NotFound,
            };
            let action = oms.evaluate_history(seq, lookup);
            let order_id = oms.get(seq).and_then(|o| o.order_id.clone());
            let mut unused = Vec::new();
            apply_reconcile_action(
                api,
                ip_bucket,
                engine,
                oms,
                seq,
                &client_id,
                order_id.as_deref(),
                action,
                now_ms,
                &mut terminal,
                &mut unused,
            )
            .await?;
            ensure!(
                unused.is_empty(),
                "history lookup for order {client_id} asked for another history lookup"
            );
        }
    }

    // Orders that needed no backfill have had their funded round.
    for &seq in &due_seqs {
        if !terminal.iter().any(|(t, ..)| *t == seq) {
            oms.clear_budget_deferral(seq);
        }
    }
    if terminal.is_empty() {
        return Ok(());
    }

    // Phase 2: one complete backfill, then release what it fully accounts for. The terminal
    // evidence is recorded first so the window below sees every venue-reported fill quantity:
    // orders the venue reports as filled beyond what was applied may have fills older than the
    // watermark (e.g. replayed `recentClosedOrders`), so read back to their creation time.
    for (seq, status, venue_filled_qty) in &terminal {
        oms.record_terminal_evidence(*seq, status, *venue_filled_qty, now_ms);
    }
    let from_override = terminal
        .iter()
        .filter_map(|(seq, ..)| oms.get(*seq))
        .filter(|o| o.has_unapplied_venue_fill())
        .map(|o| {
            o.created_at_ms
                .saturating_mul(1_000)
                .saturating_sub(max_skew_us)
        })
        .min()
        .map(|floor| floor.min(*last_fill_ts_us));
    let fills_outcome = poll_arcus_fills_paginated(
        api,
        ip_bucket,
        engine,
        oms,
        journal,
        seen_trade_ids,
        last_fill_ts_us,
        last_fills_poll_ms,
        now_ms,
        true,
        0,
        from_override,
    )
    .await?;
    for (seq, status, venue_filled_qty) in terminal {
        if oms.get(seq).is_none() {
            // A fill applied by the backfill released the order through the fill path.
            continue;
        }
        if !fills_outcome.is_complete() {
            // Not expected while the round gate reserves the worst-case weight. The deferral
            // clock keeps running from the first deferral, so a backfill that never runs fails
            // closed instead of retrying forever.
            let waited_ms = oms.defer_for_budget(seq, now_ms);
            if waited_ms > MAX_FILLS_BUDGET_WAIT_MS {
                engine.latch_external_halt();
                bail!("Arcus reconcile backfill deferred for {waited_ms} ms without IP budget");
            }
            continue;
        }
        oms.clear_budget_deferral(seq);
        if let Some(released) = oms.on_venue_terminal(seq, &status, venue_filled_qty, now_ms) {
            release_order(&released, &status, released.price, engine, journal)?;
            continue;
        }
        // The venue reports fills that a complete backfill has not applied (fills index lag).
        // Keep the reservation; fail closed if they never appear.
        let attempts = oms.record_unapplied_terminal_fill(seq, now_ms);
        if attempts >= MAX_UNAPPLIED_TERMINAL_FILL_ROUNDS {
            let (client_id, applied, reported) = oms.get(seq).map_or_else(
                || (String::new(), 0.0, 0.0),
                |o| {
                    (
                        o.client_id.clone(),
                        o.applied_fill_qty(),
                        o.venue_filled_qty,
                    )
                },
            );
            engine.latch_external_halt();
            bail!(
                "Arcus order {client_id} is {status} with {reported} filled, but /v1/fills has applied only {applied} after {attempts} complete backfills"
            );
        }
    }
    Ok(())
}

/// Act on one reconcile classification. Terminal orders and orders that need a history
/// lookup are collected for the later phases.
#[allow(clippy::too_many_arguments)]
async fn apply_reconcile_action(
    api: &dyn CanaryVenueApi,
    ip_bucket: &mut IpReadBucketGuard,
    engine: &mut ArcusRhTurnoverEngine,
    oms: &mut ArcusMakerOms,
    seq: u64,
    client_id: &str,
    order_id: Option<&str>,
    action: ReconcileOrderAction,
    now_ms: u64,
    terminal: &mut Vec<(u64, String, Option<f64>)>,
    needs_history: &mut Vec<u64>,
) -> Result<()> {
    match action {
        ReconcileOrderAction::NoChange => oms.record_reconcile_no_change(seq, now_ms),
        ReconcileOrderAction::NeedsCancelRetry => {
            let outcome = match order_id {
                Some(oid) => api.arcus_cancel_by_order_id(oid).await,
                None => api.arcus_cancel_by_client_id(client_id).await,
            };
            handle_cancel_rpc_outcome(
                seq,
                outcome,
                Some(ip_bucket),
                None,
                engine,
                oms,
                "Arcus cancel retry",
            )?;
        }
        ReconcileOrderAction::Terminal {
            status,
            venue_filled_qty,
        } => terminal.push((seq, status, venue_filled_qty)),
        ReconcileOrderAction::NeedsHistoryLookup => needs_history.push(seq),
        ReconcileOrderAction::Unresolved { reason } => {
            record_unresolved_or_halt(oms, engine, seq, &reason, now_ms)?;
        }
    }
    Ok(())
}

/// `/v1/openOrders` reads after `cancelAllOrders` before an order still resting counts as
/// stuck. Cancels are asynchronous (a `cancelAllOrders` response only acknowledges the request;
/// terminal state arrives on the `orders` channel), so the first read can still list orders.
const CANCEL_ALL_VERIFY_ATTEMPTS: u32 = 5;
const CANCEL_ALL_VERIFY_RETRY_MS: u64 = 200;

/// Read this market's `/v1/openOrders` until it is empty, up to `CANCEL_ALL_VERIFY_ATTEMPTS`
/// times. Each read is funded from the IP bucket at its worst-case weight; a bucket that cannot
/// fund one within `MAX_FILLS_BUDGET_WAIT_MS` fails closed. Returns the last read; the caller
/// decides whether a non-empty list is fatal.
async fn await_arcus_open_orders_cleared(
    api: &dyn CanaryVenueApi,
    ip_bucket: &mut IpReadBucketGuard,
    engine: &mut ArcusRhTurnoverEngine,
    ctx_label: &str,
) -> Result<Vec<ArcusOrderSnap>> {
    let mut last = Vec::new();
    for attempt in 0..CANCEL_ALL_VERIFY_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(CANCEL_ALL_VERIFY_RETRY_MS)).await;
        }
        let now_ms = unix_ms()?;
        let Some(wait_ms) = ip_bucket.ms_until_acquirable(now_ms, ARCUS_IP_WEIGHT_OPEN_ORDERS_MAX)
        else {
            engine.latch_external_halt();
            bail!("{ctx_label}: Arcus IP read bucket cannot fund /v1/openOrders");
        };
        if wait_ms > MAX_FILLS_BUDGET_WAIT_MS {
            engine.latch_external_halt();
            bail!("{ctx_label}: Arcus IP read bucket needs {wait_ms} ms to fund /v1/openOrders");
        }
        if wait_ms > 0 {
            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
        }
        let read_ms = unix_ms()?;
        ensure!(
            ip_bucket
                .try_acquire(read_ms, ARCUS_IP_WEIGHT_OPEN_ORDERS_BASE)
                .is_allowed(),
            "{ctx_label}: Arcus IP read bucket refused a funded /v1/openOrders read"
        );
        last = match api.arcus_open_orders().await {
            Ok(v) => {
                ip_bucket.record_success();
                ip_bucket
                    .consume_post_flight(read_ms, arcus_open_orders_post_flight_weight(v.len()));
                v
            }
            Err(err) => {
                bail_if_rate_limited(
                    &err,
                    Some(ip_bucket),
                    None,
                    engine,
                    unix_ms()?,
                    "Arcus /v1/openOrders after cancel_all",
                )?;
                return Err(err).with_context(|| format!("{ctx_label}: verify Arcus open orders"));
            }
        };
        if last.is_empty() {
            break;
        }
    }
    Ok(last)
}

#[allow(clippy::too_many_arguments)]
async fn recover_cancel_lease(
    api: &dyn CanaryVenueApi,
    cfg: &ArcusRhTurnoverConfig,
    ip_bucket: &mut IpReadBucketGuard,
    rh_budget: &mut LighterStandardBudget,
    engine: &mut ArcusRhTurnoverEngine,
    oms: &mut ArcusMakerOms,
    journal: &mut ExecutionJournal,
    daily_loss: &mut DailyLossGuard,
    seen_trade_ids: &mut HashSet<String>,
    last_fill_ts_us: &mut u64,
    last_fills_poll_ms: &mut u64,
    prev_rh_tx_time: &mut Option<u64>,
    observed_dual_eq: &mut f64,
    pnl_at_last_refresh: &mut f64,
) -> Result<CancelLease> {
    if let Err(err) = api.arcus_cancel_all().await {
        bail_if_rate_limited(
            &err,
            Some(ip_bucket),
            None,
            engine,
            unix_ms()?,
            "Arcus cancel_all during CancelLease recovery",
        )?;
        return Err(err).context("cancel all Arcus orders during CancelLease recovery");
    }
    // Fail closed at once if the IP bucket cannot fund the reads recovery must make (one
    // worst-case openOrders verification and a complete fills backfill) within the budget wait.
    let budget_ms = unix_ms()?;
    let recovery_weight = ARCUS_IP_WEIGHT_OPEN_ORDERS_MAX + FILLS_BACKFILL_MAX_WEIGHT;
    match ip_bucket.ms_until_acquirable(budget_ms, recovery_weight) {
        Some(wait_ms) if wait_ms <= MAX_FILLS_BUDGET_WAIT_MS => {}
        Some(wait_ms) => {
            engine.latch_external_halt();
            bail!(
                "CancelLease recovery: Arcus IP read bucket needs {wait_ms} ms to fund a fills backfill and open-orders verification"
            );
        }
        None => {
            engine.latch_external_halt();
            bail!("CancelLease recovery: Arcus IP read bucket cannot fund a fills backfill");
        }
    }
    let arc_open =
        await_arcus_open_orders_cleared(api, ip_bucket, engine, "CancelLease recovery").await?;
    ensure!(
        arc_open.is_empty(),
        "Arcus still has {} open order(s) during CancelLease recovery after {CANCEL_ALL_VERIFY_ATTEMPTS} reads",
        arc_open.len()
    );

    mandatory_fills_backfill(
        api,
        ip_bucket,
        engine,
        oms,
        journal,
        seen_trade_ids,
        last_fill_ts_us,
        last_fills_poll_ms,
        "CancelLease recovery",
    )
    .await?;

    let pos_ms = unix_ms()?;
    let _ = ip_bucket.try_acquire(pos_ms, ARCUS_IP_WEIGHT_POSITIONS);
    let arc_pos = match api.arcus_positions().await {
        Ok(p) => {
            ip_bucket.record_success();
            p
        }
        Err(err) => {
            bail_if_rate_limited(
                &err,
                Some(ip_bucket),
                None,
                engine,
                unix_ms()?,
                "Arcus positions during CancelLease recovery",
            )?;
            return Err(err);
        }
    };
    let eq_ms = unix_ms()?;
    let _ = ip_bucket.try_acquire(eq_ms, ARCUS_IP_WEIGHT_ACCOUNT);
    let arc_eq = match api.arcus_account_equity().await {
        Ok(e) => {
            ip_bucket.record_success();
            e
        }
        Err(err) => {
            bail_if_rate_limited(
                &err,
                Some(ip_bucket),
                None,
                engine,
                unix_ms()?,
                "Arcus account during CancelLease recovery",
            )?;
            return Err(err);
        }
    };
    let rh_rec_ms = unix_ms()?;
    // Active orders (1 request) + position and equity (2 requests).
    if !rh_budget.admit_within_hard_cap(rh_rec_ms, 3).is_allowed() {
        engine.latch_external_halt();
        bail!("Lighter-RH hard-cap/cooldown exhausted during CancelLease recovery");
    }
    rh_budget.record_dispatch(rh_rec_ms, 3);
    let rh_open_len = match api.rh_active_orders_count().await {
        Ok(n) => n,
        Err(err) => {
            bail_if_rate_limited(
                &err,
                None,
                Some(rh_budget),
                engine,
                unix_ms()?,
                "Lighter-RH active orders during CancelLease recovery",
            )?;
            return Err(err);
        }
    };
    ensure!(
        rh_open_len == 0,
        "Lighter-RH still has {rh_open_len} active order(s) during CancelLease recovery"
    );
    let rh_snap = match api.rh_position_and_equity(true).await {
        Ok(s) => s,
        Err(err) => {
            bail_if_rate_limited(
                &err,
                None,
                Some(rh_budget),
                engine,
                unix_ms()?,
                "Lighter-RH account during CancelLease recovery",
            )?;
            return Err(err);
        }
    };
    if let Some(tx_ts) = rh_snap.transaction_time {
        *prev_rh_tx_time = Some((*prev_rh_tx_time).map_or(tx_ts, |p| p.max(tx_ts)));
    }
    // Every fill is applied (complete backfill above) and no RH hedge is in flight (hedge
    // verification runs inline), so the venue's net position must equal what the engine still
    // intends to hedge. Adopting the REST positions without checking would drop any difference
    // unhedged. Fail-closed choice: halt rather than auto-hedge a difference whose cause (a
    // missed fill or a late RH fill) is unknown.
    let pending_net = engine.pending_hedge_net_qty();
    let venue_net_after_hedges = arc_pos + rh_snap.position + pending_net;
    let net_tol = (cfg.lot_size * 0.25).max(1e-9);
    if venue_net_after_hedges.abs() > net_tol {
        engine.latch_external_halt();
        bail!(
            "CancelLease recovery: venue net position {} (arcus={arc_pos}, rh={}) plus queued hedges {pending_net} leaves {venue_net_after_hedges} unhedged",
            arc_pos + rh_snap.position,
            rh_snap.position
        );
    }
    engine.reconcile_positions(unix_ms()?, arc_pos, rh_snap.position)?;

    // Clear all local maker slots and resolve any remaining open/accepted OMS intents.
    for ord in oms.drain_all() {
        journal.append(&turnover_intent_terminal_record(
            &ord.intent_id,
            ord.order_id.clone(),
            "canceled_lease_recovery",
            ord.applied_fill_qty(),
            ord.price,
            arc_pos,
            rh_snap.position,
            unix_ms()?,
        )?)?;
    }
    engine.reset_maker_slots_after_cancel_all();

    if let Some(rh_eq) = rh_snap.equity_usd {
        *observed_dual_eq = arc_eq + rh_eq;
        *pnl_at_last_refresh = engine.total_equity_pnl_usd();
        daily_loss.check(*observed_dual_eq, utc_day_now())?;
    }

    let mut fresh = CancelLease::new(
        api.arcus_account().clone(),
        Some(api.arcus_market_id()),
        build_cancel_lease_policy(cfg),
    )?;
    if let Err(err) = api.arcus_renew_cancel_lease(&mut fresh).await {
        bail_if_rate_limited(
            &err,
            Some(ip_bucket),
            None,
            engine,
            unix_ms()?,
            "Arcus schedule_cancel during CancelLease recovery",
        )?;
        return Err(err);
    }
    Ok(fresh)
}

#[allow(clippy::too_many_arguments)]
async fn verify_rh_hedge_fill(
    api: &dyn CanaryVenueApi,
    cfg: &ArcusRhTurnoverConfig,
    rh_budget: &mut LighterStandardBudget,
    engine: &mut ArcusRhTurnoverEngine,
    journal: &mut ExecutionJournal,
    dispatch: aleph_tx::strategy::arcus_rh_turnover::HedgeDispatch,
    qty: f64,
    px: f64,
    intent_id: String,
    prev_rh_pos: &mut f64,
    prev_rh_tx_time: &mut Option<u64>,
    rh_unverified_zero_fill_pending: &mut bool,
    rh_zero_fill_recheck_at_ms: &mut Option<u64>,
    opts: &CanaryLoopOptions,
) -> Result<()> {
    let pos_tol = (cfg.lot_size * 0.25).max(1e-9);
    let now_ms = unix_ms()?;
    ensure!(
        rh_budget
            .admit(now_ms, OrderIntentClass::EmergencyHedge, 3)
            .is_allowed()
            && !rh_budget.is_halted(),
        "Lighter-RH budget halted before hedge dispatch"
    );

    // A retry follows a partial or zero-fill classification of the previous IOC; likewise if an
    // earlier IOC took the unverified zero-fill branch, an unrelated opposite-side `retry_attempt == 0`
    // hedge could cancel out the late fill delta unless we verify venue position before sending.
    if dispatch.retry_attempt > 0 || *rh_unverified_zero_fill_pending {
        let t_pre = unix_ms()?;
        if !rh_budget.admit_within_hard_cap(t_pre, 1).is_allowed() {
            engine.latch_external_halt();
            bail!("Lighter-RH hard-cap/cooldown exhausted before retry hedge position check");
        }
        rh_budget.record_dispatch(t_pre, 1);
        let pre = match api.rh_position_and_equity(false).await {
            Ok(s) => s,
            Err(err) => {
                bail_if_rate_limited(
                    &err,
                    None,
                    Some(rh_budget),
                    engine,
                    unix_ms()?,
                    "Lighter-RH pre-retry position_evidence",
                )?;
                return Err(err);
            }
        };
        if (pre.position - *prev_rh_pos).abs() > pos_tol {
            engine.latch_external_halt();
            bail!(
                "Lighter-RH position moved before retry hedge (late fill of a previous IOC): expected {}, venue {}",
                *prev_rh_pos,
                pre.position
            );
        }
        // Advance watermark if stale/delayed tx_time progressed before we send the new IOC so the
        // pre-send check cannot leak a stale bump-advance into post-send `tx_fresh`.
        if let Some(ts) = pre.transaction_time {
            *prev_rh_tx_time = Some((*prev_rh_tx_time).map_or(ts, |p| p.max(ts)));
        }
        *rh_unverified_zero_fill_pending = false;
        *rh_zero_fill_recheck_at_ms = None;
    }

    rh_budget.record_dispatch(unix_ms()?, 1);
    let place_res = api.rh_place_ioc_hedge(dispatch.side, qty, px).await;
    if let Err(ref err) = place_res {
        bail_if_rate_limited(
            err,
            None,
            Some(rh_budget),
            engine,
            unix_ms()?,
            "Lighter-RH place_order",
        )?;
    }

    // Wait past Lighter-RH taker speed bump (`effective_replay_hedge_delay_ms()`, default 330 ms)
    // before issuing the first post-hedge verification REST poll so valid IOC hedges clear cleanly
    // in a single verification round.
    let initial_delay_ms = opts
        .hedge_verify_initial_delay_ms
        .unwrap_or_else(|| cfg.effective_replay_hedge_delay_ms());
    if initial_delay_ms > 0 {
        tokio::time::sleep(Duration::from_millis(initial_delay_ms)).await;
    }

    // On-demand post-hedge authenticated REST verification ONLY after hedge_dispatch:
    // require empty active orders AND strictly advancing/fresh transaction_time watermark
    // (or clean zero-fill IOC with empty active orders and unchanged position).
    let mut verified_snap: Option<(RhAccountSnap, bool)> = None;
    let mut last_active_cnt: Option<usize> = None;
    let mut last_snap: Option<RhAccountSnap> = None;
    let attempts = opts.hedge_verify_max_attempts.max(1);
    for attempt in 0..attempts {
        let t_now = unix_ms()?;
        if !rh_budget.admit_within_hard_cap(t_now, 2).is_allowed() {
            engine.latch_external_halt();
            bail!("Lighter-RH hard-cap/cooldown exhausted during hedge verification");
        }
        rh_budget.record_dispatch(t_now, 2);
        let active_cnt = match api.rh_active_orders_count().await {
            Ok(n) => n,
            Err(err) => {
                bail_if_rate_limited(
                    &err,
                    None,
                    Some(rh_budget),
                    engine,
                    unix_ms()?,
                    "Lighter-RH get_active_orders",
                )?;
                return Err(err);
            }
        };
        let snap = match api.rh_position_and_equity(false).await {
            Ok(s) => s,
            Err(err) => {
                bail_if_rate_limited(
                    &err,
                    None,
                    Some(rh_budget),
                    engine,
                    unix_ms()?,
                    "Lighter-RH position_evidence",
                )?;
                return Err(err);
            }
        };
        let tx_fresh = snap
            .transaction_time
            .is_some_and(|ts| prev_rh_tx_time.is_none_or(|prev| ts > prev));
        last_active_cnt = Some(active_cnt);
        last_snap = Some(snap.clone());
        if active_cnt == 0 && tx_fresh {
            verified_snap = Some((snap, true));
            break;
        }
        if attempt + 1 < attempts {
            tokio::time::sleep(Duration::from_millis(opts.hedge_verify_retry_ms)).await;
        }
    }

    let (snap, tx_fresh) = match verified_snap {
        Some(pair) => pair,
        None => {
            if place_res.is_ok()
                && last_active_cnt == Some(0)
                && let Some(snap) = last_snap
                && (snap.position - *prev_rh_pos).abs() <= 1e-12
            {
                (snap, false)
            } else {
                bail!(
                    "Lighter-RH hedge fill verification failed: stale transaction_time watermark or non-empty active orders"
                );
            }
        }
    };
    rh_budget.record_success();
    if tx_fresh {
        *prev_rh_tx_time = snap.transaction_time;
        *rh_unverified_zero_fill_pending = false;
        *rh_zero_fill_recheck_at_ms = None;
    } else {
        *rh_unverified_zero_fill_pending = true;
        *rh_zero_fill_recheck_at_ms = Some(unix_ms()?.saturating_add(1_500));
    }
    let after_pos = snap.position;
    let delta = (after_pos - *prev_rh_pos) * dispatch.side.sign();
    // Never clamp an out-of-range move away: an over-fill (double hedge) or an opposite-side move
    // means the engine and venue disagree, and absorbing it into `prev_rh_pos` would hide it.
    if delta < -pos_tol || delta > qty + pos_tol {
        engine.latch_external_halt();
        bail!(
            "Lighter-RH position change {delta} outside hedge bounds [0, {qty}]: prev={}, venue={after_pos}",
            *prev_rh_pos
        );
    }
    let filled = delta.clamp(0.0, qty);
    *prev_rh_pos = after_pos;
    let failed = place_res.is_err() && filled <= 1e-12;
    engine.on_hedge_complete(unix_ms()?, dispatch.hedge_id, filled, px, failed)?;
    journal.append(&turnover_intent_terminal_record(
        &intent_id,
        None,
        if failed { "failed" } else { "completed" },
        filled,
        px,
        engine.metrics().arc_confirmed_pos,
        after_pos,
        unix_ms()?,
    )?)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn perform_clean_shutdown(
    api: &dyn CanaryVenueApi,
    cfg: &ArcusRhTurnoverConfig,
    ip_bucket: &mut IpReadBucketGuard,
    engine: &mut ArcusRhTurnoverEngine,
    oms: &mut ArcusMakerOms,
    journal: &mut ExecutionJournal,
    seen_trade_ids: &mut HashSet<String>,
    last_fill_ts_us: &mut u64,
    last_fills_poll_ms: &mut u64,
    sig: &str,
) -> Result<()> {
    api.arcus_cancel_all()
        .await
        .context("cancel all Arcus orders during clean shutdown")?;
    // Applies late fills for the journal. The REST position check below stays authoritative,
    // so a failed backfill is logged rather than aborting the flatness verification.
    if let Err(err) = mandatory_fills_backfill(
        api,
        ip_bucket,
        engine,
        oms,
        journal,
        seen_trade_ids,
        last_fill_ts_us,
        last_fills_poll_ms,
        "clean shutdown",
    )
    .await
    {
        tracing::warn!(error = %err, "fills backfill failed during clean shutdown");
    }
    let arc_open_now =
        await_arcus_open_orders_cleared(api, ip_bucket, engine, "clean shutdown").await?;
    let rh_open_now = api
        .rh_active_orders_count()
        .await
        .context("verify Lighter-RH open orders empty during clean shutdown")?;
    let arc_pos_now = api
        .arcus_positions()
        .await
        .context("reconcile Arcus position during clean shutdown")?;
    let rh_snap_now = api
        .rh_position_and_equity(false)
        .await
        .context("reconcile Lighter-RH position during clean shutdown")?;
    engine.reconcile_positions(unix_ms()?, arc_pos_now, rh_snap_now.position)?;
    let m = engine.metrics();
    ensure!(
        arc_open_now.is_empty()
            && rh_open_now == 0
            && arc_pos_now.abs() <= 1e-9
            && rh_snap_now.position.abs() <= 1e-9
            && m.net_unhedged_pos.abs() <= 1e-9,
        "shutdown unverified after {sig}: arc_open={}, rh_open={}, arc_pos={arc_pos_now}, rh_pos={}",
        arc_open_now.len(),
        rh_open_now,
        rh_snap_now.position
    );

    for ord in oms.drain_all() {
        journal.append(&turnover_intent_terminal_record(
            &ord.intent_id,
            ord.order_id.clone(),
            "canceled",
            ord.applied_fill_qty(),
            ord.price,
            arc_pos_now,
            rh_snap_now.position,
            unix_ms()?,
        )?)?;
    }

    if cfg.require_arcus_cancel_lease {
        api.arcus_disarm_cancel_lease()
            .await
            .context("disarm Arcus CancelLease during clean shutdown")?;
    }

    journal.write_clean_shutdown(journal_ns_from_ms(unix_ms()?)?)?;
    Ok(())
}

async fn run_canary_live_inner(
    cfg: &ArcusRhTurnoverConfig,
    journal: &mut ExecutionJournal,
    api: &dyn CanaryVenueApi,
    shm_reader: &mut ShmReader,
    shutdown: impl Future<Output = &'static str>,
    opts: CanaryLoopOptions,
) -> Result<()> {
    validate_l1_address_isolation(
        api.arcus_account().address(),
        &cfg.forbidden_shared_l1_addresses,
    )?;
    let mut arcus_budget = ArcusThreePoolBudget::new(
        u32::from(api.arcus_account().index()),
        0.0,
        ArcusColdStartPacerConfig::default(),
    )?;
    arcus_budget.ip_read = IpReadBucketGuard::new(1_500, 25, 10_000, 1)?;
    let mut rh_budget = build_rh_budget(cfg)?;
    let session_epoch = journal.session_epoch();
    // `validate()` rejects negative ids; the journal stores venue market ids as u32.
    let rh_journal_market_id = u32::try_from(cfg.lighter_rh_market_id)
        .context("lighter_rh_market_id does not fit the journal market_id")?;

    let (arc_open, inv_arc, arc_start_eq, arc_rl_opt, rh_open_len, rh_start_snap) = tokio::try_join!(
        api.arcus_open_orders(),
        api.arcus_positions(),
        api.arcus_account_equity(),
        api.arcus_rate_limit(),
        api.rh_active_orders_count(),
        api.rh_position_and_equity(true),
    )?;
    let startup_ms = unix_ms()?;
    let _ = arcus_budget.ip_read.try_acquire(
        startup_ms,
        ARCUS_IP_WEIGHT_OPEN_ORDERS_BASE + ARCUS_IP_WEIGHT_POSITIONS + ARCUS_IP_WEIGHT_ACCOUNT,
    );
    arcus_budget.ip_read.consume_post_flight(
        startup_ms,
        arcus_open_orders_post_flight_weight(arc_open.len()),
    );
    if let Some(ref rl_snap) = arc_rl_opt {
        let _ = arcus_budget
            .ip_read
            .try_acquire(startup_ms, ARCUS_IP_WEIGHT_RATE_LIMIT);
        arcus_budget.sync_rate_limit_snapshot(u32::from(api.arcus_account().index()), rl_snap)?;
    }
    // Active orders (1) + position and equity (2) = 3 Lighter-RH requests at startup.
    rh_budget.record_dispatch(startup_ms, 3);

    ensure!(
        arc_open.is_empty() && rh_open_len == 0,
        "refusing live canary startup with open orders (arcus={}, rh={})",
        arc_open.len(),
        rh_open_len
    );
    let inv_rh = rh_start_snap.position;
    ensure!(
        inv_arc.abs() <= 1e-9 && inv_rh.abs() <= 1e-9,
        "refusing live canary startup with non-flat position (arcus={inv_arc}, rh={inv_rh})"
    );
    ensure_rh_standard_account(rh_start_snap.account_type, cfg)?;
    let rh_start_eq = rh_start_snap
        .equity_usd
        .context("missing starting Lighter-RH equity")?;
    let session_start_eq = arc_start_eq + rh_start_eq;
    ensure!(
        session_start_eq.is_finite() && session_start_eq > 0.0,
        "invalid unified starting equity ({session_start_eq})"
    );

    let mut daily_loss = DailyLossGuard::open(
        Some(cfg.daily_loss_state_path.clone()),
        cfg.daily_loss_limit_pct,
        session_start_eq,
        utc_day_now(),
    )?;
    daily_loss.check(session_start_eq, utc_day_now())?;

    let mut lease = CancelLease::new(
        api.arcus_account().clone(),
        Some(api.arcus_market_id()),
        build_cancel_lease_policy(cfg),
    )?;
    if cfg.require_arcus_cancel_lease {
        api.arcus_renew_cancel_lease(&mut lease).await?;
        arcus_budget.record_schedule_cancel();
    }

    journal.append(&turnover_session_start_record(
        cfg,
        session_epoch,
        unix_ms()?,
    )?)?;

    let mut engine = ArcusRhTurnoverEngine::new_live(cfg.clone())?;
    engine.reconcile_positions(unix_ms()?, inv_arc, inv_rh)?;
    tokio::pin!(shutdown);

    let max_skew_us = cfg.max_venue_clock_skew_ms.max(2_000) * 1_000;
    let mut oms = ArcusMakerOms::new();
    let mut seen_trade_ids: HashSet<String> = HashSet::new();
    let mut last_fill_ts_us = unix_ms()?.saturating_sub(max_skew_us / 1_000) * 1_000;
    let mut ws_state = PrivateWsRecoveryState::new(last_fill_ts_us);
    let mut ws_handle: Option<ArcusPrivateWs> = None;
    let mut ws_rx: Option<tokio::sync::mpsc::Receiver<PrivateWsEvent>> = None;
    if cfg.private_ws_enabled
        && opts.private_ws_enabled
        && let Some(ws_url) = opts
            .private_ws_url_override
            .clone()
            .or_else(|| api.arcus_ws_url().map(str::to_owned))
    {
        let mut ws_cfg = ArcusPrivateWsConfig::new(
            ws_url,
            api.arcus_account().address(),
            api.arcus_account().index(),
        )?;
        ws_cfg.market = Some(cfg.arcus_symbol.clone());
        ws_cfg.fills_snapshot = true;
        ws_cfg.n_fills = Some(500);
        let (handle, rx) = ArcusPrivateWs::spawn(ws_cfg)?;
        ws_handle = Some(handle);
        ws_rx = Some(rx);
    }

    let mut last_fills_poll_ms = 0_u64;
    let mut last_cost_breaker_eval_ms = unix_ms()?;
    let mut last_valuation_ms = unix_ms()?;
    let mut observed_dual_eq = session_start_eq;
    let mut pnl_at_last_refresh = 0.0_f64;
    let mut prev_rh_pos = inv_rh;
    let mut prev_rh_tx_time = rh_start_snap.transaction_time;
    let mut rh_unverified_zero_fill_pending = false;
    let mut rh_zero_fill_recheck_at_ms: Option<u64> = None;
    let mut tick_count = 0_u64;
    // Set when a halt that permits a bounded hedge drain first latches (see
    // `ArcusRhTurnoverEngine::halt_permits_hedge_drain`).
    let mut drain_started_ms: Option<u64> = None;
    // Outer daily-loss breach, re-raised once the hedge drain ends.
    let mut outer_daily_loss_err: Option<anyhow::Error> = None;
    // Shared pre-trade admission gate. It is checked in addition to the venue budgets, lease
    // and WS-recovery gates below, so it can only block more entries, never fewer.
    let mut pretrade = PreTradeRiskPipeline::new(cfg.max_inventory_usd)?;
    let pretrade_clock = Instant::now();

    let loop_result: Result<()> = async {
        loop {
            if let Some(sig) = shutdown.as_mut().now_or_never() {
                let res = perform_clean_shutdown(
                    api,
                    cfg,
                    &mut arcus_budget.ip_read,
                    &mut engine,
                    &mut oms,
                    journal,
                    &mut seen_trade_ids,
                    &mut last_fill_ts_us,
                    &mut last_fills_poll_ms,
                    sig,
                )
                .await;
                arcus_budget.record_cancel_all();
                if cfg.require_arcus_cancel_lease {
                    arcus_budget.record_schedule_cancel();
                }
                return res;
            }
            if opts.max_ticks.is_some_and(|max| tick_count >= max) {
                let res = perform_clean_shutdown(
                    api,
                    cfg,
                    &mut arcus_budget.ip_read,
                    &mut engine,
                    &mut oms,
                    journal,
                    &mut seen_trade_ids,
                    &mut last_fill_ts_us,
                    &mut last_fills_poll_ms,
                    "max_ticks",
                )
                .await;
                arcus_budget.record_cancel_all();
                if cfg.require_arcus_cancel_lease {
                    arcus_budget.record_schedule_cancel();
                }
                return res;
            }
            tick_count = tick_count.saturating_add(1);

            if cfg.require_arcus_cancel_lease && lease.needs_renewal(Instant::now()) {
                match api.arcus_renew_cancel_lease(&mut lease).await {
                    Ok(()) => arcus_budget.record_schedule_cancel(),
                    Err(err) => {
                        arcus_budget.record_schedule_cancel();
                        bail_if_rate_limited(
                            &err,
                            Some(&mut arcus_budget.ip_read),
                            None,
                            &mut engine,
                            unix_ms()?,
                            "Arcus schedule_cancel renewal",
                        )?;
                        // Non-rate-limit renewal error invalidated `lease`; fall through to full recovery.
                    }
                }
            }
            if cfg.require_arcus_cancel_lease && lease.requires_reconciliation(Instant::now()) {
                arcus_budget.record_cancel_all();
                lease = recover_cancel_lease(
                    api,
                    cfg,
                    &mut arcus_budget.ip_read,
                    &mut rh_budget,
                    &mut engine,
                    &mut oms,
                    journal,
                    &mut daily_loss,
                    &mut seen_trade_ids,
                    &mut last_fill_ts_us,
                    &mut last_fills_poll_ms,
                    &mut prev_rh_tx_time,
                    &mut observed_dual_eq,
                    &mut pnl_at_last_refresh,
                )
                .await?;
                arcus_budget.record_schedule_cancel();
                prev_rh_pos = engine.metrics().rh_confirmed_pos;
                rh_unverified_zero_fill_pending = false;
                rh_zero_fill_recheck_at_ms = None;
            }

            // Drain any queued Arcus private WS updates first (0 REST weight).
            if let Some(rx) = ws_rx.as_mut() {
                while let Ok(ev) = rx.try_recv() {
                    let ev_now_ms = unix_ms()?;
                    handle_private_ws_event(
                        ev,
                        api,
                        &mut arcus_budget,
                        &mut engine,
                        &mut oms,
                        journal,
                        &mut seen_trade_ids,
                        &mut last_fill_ts_us,
                        &mut ws_state,
                        ev_now_ms,
                        max_skew_us,
                    )
                    .await?;
                }
            }

            // Mandatory reconnect REST fill backfill barrier before restoring healthy state,
            // or fallback polling ONLY when private WS is absent / StreamLost. A poll that runs
            // always reads its whole window; one that cannot run yet (IP budget) is retried on
            // the next tick and fails closed once `MAX_FILLS_BUDGET_WAIT_MS` passes.
            let loop_now_ms = unix_ms()?;
            let mut tick_fills_complete = false;
            if ws_state.needs_fill_backfill {
                let polled = poll_arcus_fills_paginated(
                    api,
                    &mut arcus_budget.ip_read,
                    &mut engine,
                    &mut oms,
                    journal,
                    &mut seen_trade_ids,
                    &mut last_fill_ts_us,
                    &mut last_fills_poll_ms,
                    loop_now_ms,
                    true,
                    0,
                    ws_state.disconnect_watermark_us,
                )
                .await?;
                ws_state.record_backfill(polled, loop_now_ms, &mut engine)?;
                if polled.is_complete() {
                    tick_fills_complete = true;
                    ws_state.needs_fill_backfill = false;
                    ws_state.disconnect_watermark_us = None;
                    ws_state.try_mark_healthy(ws_rx.is_some());
                }
            } else if !ws_state.healthy {
                let polled = poll_arcus_fills_paginated(
                    api,
                    &mut arcus_budget.ip_read,
                    &mut engine,
                    &mut oms,
                    journal,
                    &mut seen_trade_ids,
                    &mut last_fill_ts_us,
                    &mut last_fills_poll_ms,
                    loop_now_ms,
                    false,
                    opts.fills_min_interval_ms,
                    None,
                )
                .await?;
                tick_fills_complete = polled.is_complete();
            }

            // Zero-REST PositionsUpdate invariant check: quiet pass spends 0 REST weight.
            if let Some((venue_pos, _seq, recv_ms, is_snap)) = ws_state.pending_pos_check {
                let pos_tol = (cfg.lot_size * 0.25).max(1e-6);
                if (venue_pos - engine.metrics().arc_confirmed_pos).abs() <= pos_tol {
                    ws_state.clear_position_check();
                } else {
                    ws_state.position_mismatch_active = true;
                    if is_snap || loop_now_ms.saturating_sub(recv_ms) >= 150 {
                        if !tick_fills_complete {
                            let backfill_from = ws_state
                                .disconnect_watermark_us
                                .unwrap_or_else(|| last_fill_ts_us.saturating_sub(max_skew_us));
                            let polled = poll_arcus_fills_paginated(
                                api,
                                &mut arcus_budget.ip_read,
                                &mut engine,
                                &mut oms,
                                journal,
                                &mut seen_trade_ids,
                                &mut last_fill_ts_us,
                                &mut last_fills_poll_ms,
                                loop_now_ms,
                                true,
                                0,
                                Some(backfill_from),
                            )
                            .await?;
                            ws_state.record_backfill(polled, loop_now_ms, &mut engine)?;
                            tick_fills_complete = polled.is_complete();
                        }
                        if (venue_pos - engine.metrics().arc_confirmed_pos).abs() <= pos_tol {
                            ws_state.clear_position_check();
                        } else if tick_fills_complete
                            && arcus_budget
                                .ip_read
                                .try_acquire(loop_now_ms, ARCUS_IP_WEIGHT_POSITIONS)
                                .is_allowed()
                        {
                            let rest_pos = match api.arcus_positions().await {
                                Ok(p) => {
                                    arcus_budget.ip_read.record_success();
                                    p
                                }
                                Err(err) => {
                                    bail_if_rate_limited(
                                        &err,
                                        Some(&mut arcus_budget.ip_read),
                                        None,
                                        &mut engine,
                                        unix_ms()?,
                                        "Arcus /v1/positions invariant check",
                                    )?;
                                    return Err(err);
                                }
                            };
                            if (rest_pos - engine.metrics().arc_confirmed_pos).abs() > pos_tol {
                                engine.latch_external_halt();
                                bail!(
                                    "Arcus position drift detected: ws={venue_pos}, rest={rest_pos}, engine={}",
                                    engine.metrics().arc_confirmed_pos
                                );
                            }
                            ws_state.clear_position_check();
                        }
                    }
                }
            }

            // Reconcile PendingCancel orders and terminal orders with unapplied venue fills via
            // /v1/openOrders + /v1/order + /v1/fills.
            reconcile_pending_maker_orders(
                api,
                &mut arcus_budget.ip_read,
                &mut engine,
                &mut oms,
                journal,
                &mut seen_trade_ids,
                &mut last_fill_ts_us,
                &mut last_fills_poll_ms,
                ws_state.healthy,
                loop_now_ms,
                max_skew_us,
            )
            .await?;

            // Every 60 s (`cfg.cost_breaker_eval_interval_ms`), non-blockingly reconcile Arcus
            // fills (`poll_arcus_fills_paginated`) and recalculate `$/M` without stalling hedges.
            if loop_now_ms.saturating_sub(last_cost_breaker_eval_ms)
                >= cfg.cost_breaker_eval_interval_ms
            {
                let _ = try_nonblocking_cost_breaker_eval(
                    api,
                    &mut arcus_budget.ip_read,
                    &mut engine,
                    &mut oms,
                    journal,
                    &mut seen_trade_ids,
                    &mut last_fill_ts_us,
                    &mut last_fills_poll_ms,
                    &mut last_cost_breaker_eval_ms,
                    loop_now_ms,
                )
                .await?;
            }
            // Deferrals never advance `last_cost_breaker_eval_ms`, so a hedge backlog or a
            // starved IP budget latches `CostBreakerStale` cleanly; pending RH hedges and
            // Arcus slot cancellations execute below via `on_book` before exiting the loop.
            engine.enforce_cost_breaker_freshness(loop_now_ms, last_cost_breaker_eval_ms);

            // Mandatory dual-leg SHM BBO (zero REST BBO fallback).
            let now_ms = unix_ms()?;
            let (arc_book, rh_book) = read_shm_books_raw(shm_reader, cfg, now_ms);
            if rh_book.is_valid() {
                api.rh_set_max_worst_case_position(cfg.max_inventory_usd / rh_book.mid().max(1e-6));
            }

            if now_ms.saturating_sub(last_valuation_ms) >= opts.valuation_refresh_interval_ms
                && rh_budget
                    .admit(now_ms, OrderIntentClass::RiskIncreasingEntry, 2)
                    .is_allowed()
                && arcus_budget
                    .ip_read
                    .try_acquire(now_ms, ARCUS_IP_WEIGHT_ACCOUNT)
                    .is_allowed()
            {
                last_valuation_ms = now_ms;
                let arc_eq = match api.arcus_account_equity().await {
                    Ok(e) => e,
                    Err(err) => {
                        bail_if_rate_limited(
                            &err,
                            Some(&mut arcus_budget.ip_read),
                            None,
                            &mut engine,
                            unix_ms()?,
                            "Arcus account valuation",
                        )?;
                        return Err(err);
                    }
                };
                // `rh_position_and_equity(true)` sends two requests (position + account).
                rh_budget.record_dispatch(now_ms, 2);
                let rh_snap = match api.rh_position_and_equity(true).await {
                    Ok(s) => s,
                    Err(err) => {
                        bail_if_rate_limited(
                            &err,
                            None,
                            Some(&mut rh_budget),
                            &mut engine,
                            unix_ms()?,
                            "Lighter-RH account valuation",
                        )?;
                        return Err(err);
                    }
                };
                // RH-leg position invariant. Hedge verification runs inline, so no RH order is
                // in flight here and the venue position must equal the engine's confirmed one.
                let rh_tol = (cfg.lot_size * 0.25).max(1e-6);
                let rh_engine_pos = engine.metrics().rh_confirmed_pos;
                if (rh_snap.position - rh_engine_pos).abs() > rh_tol {
                    engine.latch_external_halt();
                    bail!(
                        "Lighter-RH position drift detected: venue={}, engine={rh_engine_pos}",
                        rh_snap.position
                    );
                }
                if let Some(ts) = rh_snap.transaction_time {
                    prev_rh_tx_time = Some(prev_rh_tx_time.map_or(ts, |p| p.max(ts)));
                }
                rh_unverified_zero_fill_pending = false;
                rh_zero_fill_recheck_at_ms = None;
                if let Some(rh_eq) = rh_snap.equity_usd {
                    observed_dual_eq = arc_eq + rh_eq;
                    pnl_at_last_refresh = engine.total_equity_pnl_usd();
                }
            }

            // Lightweight delayed recheck for unverified zero-fill IOCs (covers residual risk
            // when remaining < min_order_size does not trigger a retry within 60 s).
            if rh_unverified_zero_fill_pending
                && rh_zero_fill_recheck_at_ms.is_some_and(|t| now_ms >= t)
                && rh_budget.admit_within_hard_cap(now_ms, 1).is_allowed()
            {
                rh_budget.record_dispatch(now_ms, 1);
                let snap = match api.rh_position_and_equity(false).await {
                    Ok(s) => {
                        rh_budget.record_success();
                        s
                    }
                    Err(err) => {
                        bail_if_rate_limited(
                            &err,
                            None,
                            Some(&mut rh_budget),
                            &mut engine,
                            unix_ms()?,
                            "Lighter-RH zero-fill recheck",
                        )?;
                        return Err(err);
                    }
                };
                let rh_tol = (cfg.lot_size * 0.25).max(1e-6);
                if (snap.position - prev_rh_pos).abs() > rh_tol {
                    engine.latch_external_halt();
                    bail!(
                        "Lighter-RH delayed zero-fill check detected late fill: expected {prev_rh_pos}, venue {}",
                        snap.position
                    );
                }
                if let Some(ts) = snap.transaction_time {
                    prev_rh_tx_time = Some(prev_rh_tx_time.map_or(ts, |p| p.max(ts)));
                }
                rh_unverified_zero_fill_pending = false;
                rh_zero_fill_recheck_at_ms = None;
            }

            // A breach is persisted by the guard before it errors. Latch it into the engine so
            // `on_book` cancels the slots and dispatches due RH hedges, and re-raise the error
            // once the bounded drain below ends.
            if outer_daily_loss_err.is_none() {
                let unified_eq =
                    observed_dual_eq + (engine.total_equity_pnl_usd() - pnl_at_last_refresh);
                if let Err(err) = daily_loss.check(unified_eq, utc_day_now()) {
                    engine.latch_halt(aleph_tx::strategy::arcus_rh_turnover::HaltReason::DailyLossLimit);
                    outer_daily_loss_err = Some(err);
                }
            }

            let step = engine.on_book(now_ms, arc_book, rh_book)?;

            if let Some(dispatch) = step.hedge_dispatch {
                let intent_id = format!("rh-{session_epoch:04x}-{:012x}", dispatch.hedge_id);
                let qty = round_qty_down_to_lot(dispatch.qty, cfg.lot_size);
                // The engine only dispatches lot multiples of at least `min_order_size` and
                // carries smaller remainders; a smaller IOC here is an engine bug, not a hedge
                // failure to count.
                if qty + 1e-12 < cfg.min_order_size || qty <= 0.0 {
                    engine.latch_external_halt();
                    bail!(
                        "refusing Lighter-RH hedge {} of {} (lot-rounded {qty}) below min_order_size {}",
                        dispatch.hedge_id,
                        dispatch.qty,
                        cfg.min_order_size
                    );
                }
                let px = round_price_to_tick(
                    dispatch.limit_price,
                    cfg.tick_size,
                    dispatch.side.opposite(),
                );
                journal.append(&turnover_intent_open_record(
                    &intent_id,
                    LIGHTER_RH_JOURNAL_VENUE,
                    rh_journal_market_id,
                    "lighter_rh_ioc_hedge",
                    dispatch.side,
                    qty,
                    px,
                    unix_ms()?,
                )?)?;
                verify_rh_hedge_fill(
                    api,
                    cfg,
                    &mut rh_budget,
                    &mut engine,
                    journal,
                    dispatch,
                    qty,
                    px,
                    intent_id,
                    &mut prev_rh_pos,
                    &mut prev_rh_tx_time,
                    &mut rh_unverified_zero_fill_pending,
                    &mut rh_zero_fill_recheck_at_ms,
                    &opts,
                )
                .await?;
            }

            let lease_ok =
                !cfg.require_arcus_cancel_lease || lease.allows_new_exposure(Instant::now());
            for act in step.quote_slice().iter().flatten() {
                match *act {
                    QuoteActionKind::Cancel { side: _, order_seq } => {
                        let Some(ord) = oms.request_cancel(order_seq, unix_ms()?).cloned() else {
                            continue;
                        };
                        arcus_budget.record_cancel_order();
                        let outcome = if let Some(oid) = ord.order_id.as_deref() {
                            api.arcus_cancel_by_order_id(oid).await
                        } else {
                            api.arcus_cancel_by_client_id(&ord.client_id).await
                        };
                        handle_cancel_rpc_outcome(
                            order_seq,
                            outcome,
                            None,
                            Some(&mut arcus_budget),
                            &mut engine,
                            &mut oms,
                            "Arcus cancel",
                        )?;
                        // On Accepted202 / OrderNotFound / Uncertain: keep PendingCancel & reserve!
                    }
                    QuoteActionKind::PlacePostOnly {
                        side,
                        price,
                        qty,
                        order_seq,
                    } => {
                        let arc_pos_now = engine.metrics().arc_confirmed_pos;
                        let is_reducing = (arc_pos_now > 1e-9 && side == OrderSide::Sell)
                            || (arc_pos_now < -1e-9 && side == OrderSide::Buy);
                        let intent_class = if is_reducing {
                            OrderIntentClass::ReduceOnlyExit
                        } else {
                            OrderIntentClass::RiskIncreasingEntry
                        };
                        let ws_blocks_entry = !is_reducing
                            && (ws_state.needs_fill_backfill || ws_state.position_mismatch_active);
                        let arc_order_ok = arcus_budget
                            .admit_order_write(now_ms, intent_class)
                            .is_allowed();
                        let rh_entry_ok = rh_budget.admit(now_ms, intent_class, 3).is_allowed();
                        let pretrade_input = pretrade_risk_input(
                            is_reducing,
                            &engine,
                            side,
                            price,
                            pretrade_clock.elapsed(),
                            outer_daily_loss_err.is_some() || daily_loss.brake_tier() >= 4,
                            lease_ok,
                            arc_order_ok && rh_entry_ok,
                            ws_blocks_entry,
                            &mut pretrade,
                        );
                        let pretrade_ok = pretrade.evaluate(&pretrade_input).is_allowed();
                        if !lease_ok
                            || ws_blocks_entry
                            || !arc_order_ok
                            || !rh_entry_ok
                            || !pretrade_ok
                            || arcus_budget.ip_read.is_halted()
                        {
                            // Never transmitted to venue: release engine's unsubmitted Active slot.
                            engine.on_cancel_ack(unix_ms()?, side, Some(order_seq))?;
                            continue;
                        }
                        let cid = format_arcus_client_id(session_epoch, order_seq)?;
                        let intent_id = cid.clone();
                        journal.append(&turnover_intent_open_record(
                            &intent_id,
                            ARCUS_JOURNAL_VENUE,
                            u32::from(api.arcus_market_id()),
                            "arcus_alo_maker",
                            side,
                            qty,
                            price,
                            unix_ms()?,
                        )?)?;
                        oms.on_place_submit(
                            order_seq,
                            side,
                            cid.clone(),
                            intent_id.clone(),
                            price,
                            qty,
                            unix_ms()?,
                        );
                        arcus_budget.record_order_write();
                        let receipt = api
                            .arcus_place_alo(
                                side,
                                decimal_from_f64_exact(qty)?,
                                decimal_from_f64_exact(price)?,
                                &cid,
                            )
                            .await;
                        match receipt {
                            Ok(r)
                                if (r.http_status == 202 || r.http_status == 200)
                                    && r.rejection_reason.is_none() =>
                            {
                                oms.on_place_receipt(
                                    order_seq,
                                    r.http_status,
                                    r.order_id.clone(),
                                    &r.status,
                                );
                                // Write IntentAccepted202 (remains UNRESOLVED until terminal fill/cancel!).
                                // Turnover Arcus intent ids are the venue client id.
                                journal.append(&turnover_intent_accepted_record(
                                    &intent_id,
                                    r.order_id,
                                    r.http_status,
                                    r.status,
                                    unix_ms()?,
                                )?)?;
                            }
                            Ok(r) => {
                                oms.on_place_rejected(order_seq);
                                journal.append(&turnover_intent_not_sent_record(
                                    &intent_id,
                                    r.rejection_reason.unwrap_or(r.status),
                                    unix_ms()?,
                                )?)?;
                                engine.on_cancel_ack(unix_ms()?, side, Some(order_seq))?;
                            }
                            Err(err) => {
                                if let Some(retry_after) = classify_rate_limit_error(&err) {
                                    let _ = arcus_budget
                                        .record_write_rate_limit(unix_ms()?, retry_after);
                                }
                                bail_if_rate_limited(
                                    &err,
                                    Some(&mut arcus_budget.ip_read),
                                    None,
                                    &mut engine,
                                    unix_ms()?,
                                    "Arcus place_limit",
                                )?;
                                // Guaranteed unsent failures (`Rejected` or `errorType: "Transmission"`) release immediately.
                                if matches!(
                                    err.downcast_ref::<ExecutionError>(),
                                    Some(
                                        ExecutionError::Rejected { .. }
                                            | ExecutionError::TransmissionFailed { .. }
                                    )
                                ) {
                                    oms.on_place_rejected(order_seq);
                                    journal.append(&turnover_intent_not_sent_record(
                                        &intent_id,
                                        err.to_string(),
                                        unix_ms()?,
                                    )?)?;
                                    engine.on_cancel_ack(unix_ms()?, side, Some(order_seq))?;
                                } else {
                                    // Uncertain outcome: keep PendingCreate in OMS & reserve until reconciled.
                                    oms.request_cancel(order_seq, unix_ms()?);
                                }
                            }
                        }
                    }
                }
            }

            // Bounded hedge drain: a budget or exposure halt keeps the loop alive for at most
            // `live_hedge_dispatch_delay_ms + 1000` ms while RH hedges are still queued, so a hedge
            // that was not yet due is dispatched instead of stranded. The halted engine quotes nothing.
            if engine.halt_permits_hedge_drain() {
                drain_started_ms.get_or_insert(now_ms);
            }
            let draining_hedge = drain_started_ms.is_some_and(|since| {
                engine.halt_permits_hedge_drain()
                    && engine.pending_hedge_net_qty().abs() > 1e-12
                    && now_ms.saturating_sub(since)
                        <= cfg.live_hedge_dispatch_delay_ms.saturating_add(1_000)
            });
            if engine.is_halted() && !draining_hedge {
                if let Some(err) = outer_daily_loss_err.take() {
                    return Err(err);
                }
                bail!("halted live canary: {:?}", engine.halt_reason());
            }

            // Event-driven wakeup on WS private message or poll interval (zero spin-loop on 2-core hosts).
            if let Some(rx) = ws_rx.as_mut() {
                tokio::select! {
                    biased;
                    ev_opt = rx.recv() => {
                        match ev_opt {
                            Some(ev) => {
                                let ev_now_ms = unix_ms()?;
                                handle_private_ws_event(
                                    ev,
                                    api,
                                    &mut arcus_budget,
                                    &mut engine,
                                    &mut oms,
                                    journal,
                                    &mut seen_trade_ids,
                                    &mut last_fill_ts_us,
                                    &mut ws_state,
                                    ev_now_ms,
                                    max_skew_us,
                                )
                                .await?;
                            }
                            None => {
                                ws_state.mark_stream_interrupted(last_fill_ts_us);
                                ws_rx = None;
                            }
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(cfg.poll_interval_ms)) => {}
                }
            } else {
                tokio::time::sleep(Duration::from_millis(cfg.poll_interval_ms)).await;
            }
        }
    }
    .await;

    if let Some(ws) = ws_handle.take() {
        ws.shutdown().await;
    }
    loop_result
}

async fn run_canary_live_with_api(
    cfg: &ArcusRhTurnoverConfig,
    confirm_live_canary: bool,
    api: &dyn CanaryVenueApi,
    shutdown: impl Future<Output = &'static str>,
    opts: CanaryLoopOptions,
) -> Result<()> {
    cfg.validate_live_canary(confirm_live_canary)?;
    validate_l1_address_isolation(
        api.arcus_account().address(),
        &cfg.forbidden_shared_l1_addresses,
    )?;
    let mut journal = ExecutionJournal::open_and_check_restart(&cfg.journal_path)?;
    let mut lock_path = cfg.daily_loss_state_path.as_os_str().to_owned();
    lock_path.push(".lock");
    let _guard_lock = lock_state_file(Path::new(&lock_path))?;

    let mut shm_reader = ShmReader::open(&cfg.bbo_shm_path, NUM_SYMBOLS)
        .with_context(|| format!("live canary requires BBO SHM at {}", cfg.bbo_shm_path))?;

    let res = run_canary_live_inner(cfg, &mut journal, api, &mut shm_reader, shutdown, opts).await;
    if let Err(ref err) = res {
        let _ = api.arcus_cancel_all().await;
        let open_orders_arcus = api.arcus_open_orders().await.ok().map(|v| v.len());
        let open_orders_rh = api.rh_active_orders_count().await.ok();
        let arc_pos = api.arcus_positions().await.ok();
        let rh_pos = api
            .rh_position_and_equity(false)
            .await
            .ok()
            .map(|s| s.position);
        // Best effort: unresolved_count is this session's in-memory unresolved intents.
        let journal_ns = unix_ms()
            .ok()
            .and_then(|ms| journal_ns_from_ms(ms).ok())
            .unwrap_or(JournalNs(0));
        let _ = journal.write_shutdown_unverified_with_positions(
            err.to_string(),
            Some(turnover_shutdown_audit(
                open_orders_arcus,
                open_orders_rh,
                arc_pos,
                rh_pos,
            )),
            journal_ns,
        );
    }
    res
}

async fn run_canary_live(
    config_path: &Path,
    env_path: &Path,
    confirm_live_canary: bool,
) -> Result<()> {
    let cfg = load_config(config_path)?;
    // Fail-closed live canary gates: refuses if dry_run=true, live_enabled=false, shm_enabled=false, or missing flag.
    cfg.validate_live_canary(confirm_live_canary)?;

    let env_map = read_env_map(env_path)?;
    let (arc_account, arc_key, arc_idx, arc_addr) = parse_arcus_creds(&env_map)?;
    validate_env_l1_isolation(&cfg, &arc_addr, &env_map)?;
    let (rh_account_idx, _rh_chain) = validate_lighter_rh_env(&cfg, &env_map)?;
    let lighter_creds = LighterCredentials::from_env(|k| env_map.get(k).cloned())?;
    ensure!(
        lighter_creds.domain()? == LighterDomain::RobinhoodMainnet || cfg.network == "testnet",
        "Lighter credentials domain does not match RobinhoodMainnet"
    );

    let arc_net = arcus_network(&cfg.network)?;
    let rh_url = lighter_rh_base_url(&cfg.network)?;
    let http = build_http_client()?;
    let arc_info = ArcusInfo::new(arc_net)?;
    let arc_trading = ArcusTrading::new(arc_net, ArcusSigner::new(arc_key, &arc_addr, arc_idx)?)?;
    let _ = arc_trading.warm_http().await;

    // Fails closed on non-Linux x86-64 because LighterSigner::new rejects unsupported platforms.
    let lighter_trading =
        LighterTrading::with_credentials(cfg.lighter_rh_market_id, lighter_creds).await?;
    lighter_trading.validate_symbol(&cfg.symbol)?;
    // Lighter-RH must represent `lot_size` (and the hedge limit price tick) exactly.
    lighter_trading
        .validate_precision(cfg.tick_size, cfg.lot_size)
        .context("lot_size/tick_size not representable on Lighter-RH")?;

    let arc_markets = arc_info.markets().await?;
    let arc_market: ArcusMarket = arc_markets
        .into_iter()
        .find(|m| {
            m.market_display_name
                .eq_ignore_ascii_case(&cfg.arcus_symbol)
        })
        .with_context(|| format!("unknown Arcus market {}", cfg.arcus_symbol))?;
    // The Lighter-RH step is checked above through the signer's market precision.
    validate_lot_multiple(cfg.lot_size, arc_market.step_size, "Arcus stepSize")?;

    let api = LiveVenueApi {
        arc_net,
        arc_account,
        arc_market,
        arc_info,
        arc_trading,
        lighter_trading,
        http,
        rh_url,
        rh_account_idx,
    };
    let shutdown = registered_shutdown()?;
    run_canary_live_with_api(
        &cfg,
        confirm_live_canary,
        &api,
        shutdown,
        CanaryLoopOptions::default(),
    )
    .await
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    match parse_command(&args)? {
        Command::Check { config } => {
            let out = run_check(&config)?;
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(())
        }
        Command::ProbePublic {
            samples,
            arcus_symbol,
            rh_market_id,
        } => run_probe_public(samples, &arcus_symbol, rh_market_id).await,
        Command::Replay {
            config,
            tape,
            strict_through_prob,
        } => run_replay(&config, &tape, strict_through_prob),
        Command::Shadow {
            config,
            duration_secs,
        } => run_shadow(&config, duration_secs).await,
        Command::CanaryPreflight { config, env_path } => {
            run_canary_preflight(&config, &env_path).await
        }
        Command::CanaryLive {
            config,
            env_path,
            confirm_live_canary,
        } => run_canary_live(&config, &env_path, confirm_live_canary).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aleph_tx::strategy::arcus_rh_turnover::MakerOrderState;

    fn temp_file(name: &str, body: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = env::temp_dir().join(format!("arht_{nanos}_{name}"));
        fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn example_canary_toml_passes_check_and_refuses_live_without_gates() {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let cfg_path = manifest_dir.join("examples/arcus_rh_turnover_canary.toml");
        let check = run_check(&cfg_path).unwrap();
        assert_eq!(check["status"], "Configuration OK");
        assert_eq!(check["dry_run"], true);
        assert_eq!(check["live_enabled"], false);
        assert_eq!(check["hedge_delay_ms"], 330);

        let cfg = load_config(&cfg_path).unwrap();
        assert!(cfg.validate_live_canary(true).is_err());
    }

    #[test]
    fn check_rejects_zero_hedge_delay_and_unknown_fields() {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let raw = fs::read_to_string(manifest_dir.join("examples/arcus_rh_turnover_canary.toml"))
            .unwrap();
        let zero_delay = raw.replace("hedge_delay_ms = 330", "hedge_delay_ms = 0");
        assert_ne!(raw, zero_delay);
        let path = temp_file("zero_delay.toml", &zero_delay);
        let err = run_check(&path).unwrap_err();
        assert!(err.to_string().contains("hedge_delay_ms"), "err={err}");
        fs::remove_file(path).unwrap();

        let unknown = format!("{raw}\nbogus_field = 123\n");
        let path2 = temp_file("unknown.toml", &unknown);
        assert!(run_check(&path2).is_err());
        fs::remove_file(path2).unwrap();
    }

    #[test]
    fn cli_requires_confirm_live_canary_flag_for_canary() {
        let args = vec![
            "--canary".to_owned(),
            "examples/arcus_rh_turnover_canary.toml".to_owned(),
            "--env".to_owned(),
            "dummy.env".to_owned(),
        ];
        let err = parse_command(&args).unwrap_err();
        assert!(err.to_string().contains("--confirm-live-canary"));
    }

    #[test]
    fn journal_rejects_dirty_unresolved_intent_and_unverified_shutdown() {
        let jpath = temp_file("dirty_journal.ndjson", "");
        let mut j = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
        j.append(
            &turnover_intent_open_record(
                "i1",
                LIGHTER_RH_JOURNAL_VENUE,
                15,
                "lighter_rh_ioc_hedge",
                OrderSide::Sell,
                1.0,
                100.0,
                1_000,
            )
            .unwrap(),
        )
        .unwrap();
        drop(j);
        let err = ExecutionJournal::check_clean_restart(&jpath).unwrap_err();
        assert!(err.to_string().contains("unresolved intents"));
        fs::remove_file(aleph_tx::execution::epoch_sidecar_path(&jpath)).unwrap();
        fs::remove_file(jpath).unwrap();
    }

    #[test]
    fn replay_cli_parses_async_jsonl_tape_and_enforces_cutoff() {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let mut cfg =
            load_config(&manifest_dir.join("examples/arcus_rh_turnover_canary.toml")).unwrap();
        cfg.entry_edge_bps = -0.5;
        cfg.fx_drag_bps = 0.0;
        cfg.declared_end_ms = Some(1_700_000_002_000);
        let jsonl = [
            r#"{"kind":"arcus_book","now_ms":1700000000000,"bid":99.99,"ask":100.01,"bid_sz":4.0,"ask_sz":4.0}"#,
            r#"{"kind":"hedge_book","now_ms":1700000000000,"bid":99.99,"ask":100.01,"bid_sz":4.0,"ask_sz":4.0}"#,
            r#"{"kind":"arcus_trade","now_ms":1700000000200,"side":"SELL","price":99.99,"size":2.5}"#,
            r#"{"kind":"hedge_book","now_ms":1700000000600,"bid":99.99,"ask":100.01,"bid_sz":4.0,"ask_sz":4.0}"#,
            r#"{"kind":"arcus_trade","now_ms":1700000003000,"side":"BUY","price":105.00,"size":5.0}"#,
        ]
        .join("\n");
        let tape_path = temp_file("async_tape.jsonl", &jsonl);
        let events = read_tape(&tape_path).unwrap();
        let rep = run_deterministic_replay(cfg, &events, 0.0).unwrap();
        assert_eq!(rep.events_processed, 4);
        assert_eq!(rep.ignored_post_cutoff_events, 1);
        assert_eq!(rep.passive_fills, 1);
        assert_eq!(rep.hedges_completed, 1);
        assert!(rep.terminal_residual_notional_usd < 1e-9);
        fs::remove_file(tape_path).unwrap();
    }

    fn write_test_shm_file(
        path: &Path,
        symbol_id: u16,
        arc_exch: u8,
        rh_exch: u8,
        arc_book: Option<(f64, f64, f64, f64, u64)>,
        rh_book: Option<(f64, f64, f64, f64, u64)>,
    ) {
        use aleph_tx::shm_reader::{NUM_EXCHANGES, SHM_MAGIC_V12, ShmBboMessage};
        let header_bytes = NUM_SYMBOLS * 8;
        let slot_size = std::mem::size_of::<ShmBboMessage>();
        let total = header_bytes + NUM_SYMBOLS * NUM_EXCHANGES * slot_size;
        let mut buf = vec![0_u8; total];
        let magic_offset = header_bytes + 48;
        buf[magic_offset..magic_offset + 16].copy_from_slice(&SHM_MAGIC_V12);

        let write_slot = |buf: &mut [u8], exch: u8, data: (f64, f64, f64, f64, u64)| {
            let offset = header_bytes
                + (usize::from(symbol_id) * NUM_EXCHANGES + usize::from(exch)) * slot_size;
            let msg = ShmBboMessage {
                seqlock: 2,
                msg_type: 1,
                exchange_id: exch,
                symbol_id,
                timestamp_ns: data.4,
                bid_price: data.0,
                bid_size: data.2,
                ask_price: data.1,
                ask_size: data.3,
                _reserved: [0; 16],
            };
            let raw = unsafe {
                std::slice::from_raw_parts((&msg as *const ShmBboMessage).cast::<u8>(), slot_size)
            };
            buf[offset..offset + slot_size].copy_from_slice(raw);
        };
        if let Some(d) = arc_book {
            write_slot(&mut buf, arc_exch, d);
        }
        if let Some(d) = rh_book {
            write_slot(&mut buf, rh_exch, d);
        }
        fs::write(path, buf).unwrap();
    }

    fn base_live_test_cfg(dir: &Path, shm_path: &Path) -> ArcusRhTurnoverConfig {
        let cfg = ArcusRhTurnoverConfig {
            dry_run: false,
            live_enabled: true,
            require_arcus_cancel_lease: true,
            shm_enabled: true,
            bbo_shm_path: shm_path.display().to_string(),
            journal_path: dir.join("journal.ndjson"),
            daily_loss_state_path: dir.join("daily_loss.json"),
            entry_edge_bps: -1.0,
            fx_drag_bps: 0.0,
            poll_interval_ms: 10,
            max_book_age_ms: 5_000,
            cancel_lease_lifetime_secs: 30,
            cancel_lease_refresh_after_secs: 10,
            cancel_lease_stop_before_expiry_secs: 8,
            ..Default::default()
        };
        cfg.validate_live_canary(true).unwrap();
        cfg
    }

    fn test_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!("arht_suite_{nanos}_{tag}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Full-capacity Arcus IP bucket holding exactly `tokens` at `at_ms`, which models a
    /// temporarily exhausted budget for a call made at the same `at_ms`.
    fn drained_ip_bucket(tokens: u32, at_ms: u64) -> IpReadBucketGuard {
        let mut bucket = IpReadBucketGuard::default();
        assert!(
            bucket
                .try_acquire(at_ms, bucket.capacity() - tokens)
                .is_allowed()
        );
        bucket
    }

    #[derive(Debug, Default)]
    struct FakeVenueState {
        /// Overrides the fake `/api/v1/account` `account_type` (default Standard `0`).
        rh_account_type: Option<serde_json::Value>,
        arcus_equity: f64,
        rh_equity: f64,
        arcus_pos: f64,
        rh_pos: f64,
        rh_tx_time: u64,
        rh_active_orders: usize,
        arcus_open_orders: Vec<serde_json::Value>,
        /// Rows served by `GET /v1/orders` (order history).
        arcus_order_history: Vec<serde_json::Value>,
        /// `arcus_open_orders` is cleared after this many `/v1/openOrders` reads (async cancel).
        clear_open_orders_after_reads: Option<usize>,
        open_orders_reads: usize,
        arcus_order_lookup: HashMap<String, Vec<(u16, serde_json::Value)>>,
        arcus_fills: Vec<serde_json::Value>,
        next_place_responses: std::collections::VecDeque<(u16, serde_json::Value)>,
        next_cancel_responses: std::collections::VecDeque<(u16, serde_json::Value)>,
        next_fills_status: Option<(u16, serde_json::Value)>,
        next_schedule_responses: std::collections::VecDeque<(u16, serde_json::Value)>,
        next_rh_send_tx: std::collections::VecDeque<(u16, serde_json::Value)>,
        next_rh_active_orders: std::collections::VecDeque<(u16, serde_json::Value)>,
        disarm_calls: usize,
        arm_calls: usize,
        cancel_all_calls: usize,
        rh_bbo_calls: usize,
        seen_paths: Vec<String>,
        fail_disarm: bool,
        rh_fill_qty_on_send: f64,
        advance_rh_tx_on_send: bool,
        rh_send_tx_bump_ms: u64,
        exclusive_fills_to: bool,
    }

    struct FakeVenueHandle {
        base_url: String,
        state: std::sync::Arc<tokio::sync::Mutex<FakeVenueState>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for FakeVenueHandle {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn spawn_fake_venue(initial: FakeVenueState) -> FakeVenueHandle {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = std::sync::Arc::new(tokio::sync::Mutex::new(initial));
        let st = state.clone();

        let task = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let st_conn = st.clone();
                tokio::spawn(async move {
                    let mut reader = tokio::io::BufReader::new(socket);
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let parts: Vec<&str> = req_line.split_whitespace().collect();
                    let method = parts.first().copied().unwrap_or("");
                    let target = parts.get(1).copied().unwrap_or("/");
                    let (path, query) = target.split_once('?').unwrap_or((target, ""));

                    let mut content_len = 0_usize;
                    loop {
                        let mut hdr = String::new();
                        if reader.read_line(&mut hdr).await.unwrap_or(0) == 0 || hdr == "\r\n" {
                            break;
                        }
                        if let Some((k, v)) = hdr.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                    let mut body_bytes = vec![0_u8; content_len];
                    if content_len > 0 {
                        let _ = reader.read_exact(&mut body_bytes).await;
                    }
                    let body_json: serde_json::Value =
                        serde_json::from_slice(&body_bytes).unwrap_or_else(|_| json!({}));

                    let (status_code, resp_json) = {
                        let mut s = st_conn.lock().await;
                        s.seen_paths.push(format!("{method} {target}"));
                        match (method, path) {
                            ("GET", "/v1/openOrders") => {
                                let body = json!({ "orders": s.arcus_open_orders });
                                s.open_orders_reads += 1;
                                if s.clear_open_orders_after_reads
                                    .is_some_and(|n| s.open_orders_reads >= n)
                                {
                                    s.arcus_open_orders.clear();
                                }
                                (200, body)
                            }
                            ("GET", "/v1/orders") => {
                                (200, json!({ "orders": s.arcus_order_history }))
                            }
                            ("GET", p) if p.starts_with("/v1/order/") => {
                                let oid = p.trim_start_matches("/v1/order/");
                                if let Some(q) = s.arcus_order_lookup.get_mut(oid)
                                    && !q.is_empty()
                                {
                                    if q.len() > 1 {
                                        q.remove(0)
                                    } else {
                                        q[0].clone()
                                    }
                                } else {
                                    (404, json!({ "error": "not found" }))
                                }
                            }
                            ("GET", "/v1/fills") => {
                                if let Some((code, val)) = s.next_fills_status.take() {
                                    (code, val)
                                } else {
                                    let mut from_us = 0_u64;
                                    let mut to_us = u64::MAX;
                                    let mut limit = 1_000_usize;
                                    for kv in query.split('&') {
                                        if let Some((k, v)) = kv.split_once('=') {
                                            match k {
                                                "from" => from_us = v.parse().unwrap_or(0),
                                                "to" => to_us = v.parse().unwrap_or(u64::MAX),
                                                "limit" => limit = v.parse().unwrap_or(1_000),
                                                _ => {}
                                            }
                                        }
                                    }
                                    let mut filtered: Vec<serde_json::Value> = s
                                        .arcus_fills
                                        .iter()
                                        .filter(|f| {
                                            let ts = f["createdAt"].as_u64().unwrap_or(0);
                                            if s.exclusive_fills_to {
                                                ts >= from_us && ts < to_us
                                            } else {
                                                ts >= from_us && ts <= to_us
                                            }
                                        })
                                        .cloned()
                                        .collect();
                                    filtered.sort_by(|a, b| {
                                        b["createdAt"]
                                            .as_u64()
                                            .unwrap_or(0)
                                            .cmp(&a["createdAt"].as_u64().unwrap_or(0))
                                    });
                                    filtered.truncate(limit);
                                    (200, json!({ "fills": filtered }))
                                }
                            }
                            ("GET", "/v1/positions") => {
                                let mut map = serde_json::Map::new();
                                if s.arcus_pos.abs() > 1e-12 {
                                    map.insert(
                                        "1".to_owned(),
                                        json!({
                                            "marketId": 1,
                                            "marketDisplayName": "NVDA-USD",
                                            "side": if s.arcus_pos >= 0.0 { "LONG" } else { "SHORT" },
                                            "size": s.arcus_pos.to_string(),
                                        }),
                                    );
                                }
                                (200, json!({ "positions": map }))
                            }
                            ("GET", "/v1/account") => (
                                200,
                                json!({
                                    "accountIndex": 0,
                                    "address": "0x1111111111111111111111111111111111111111",
                                    "netQuoteBalance": s.arcus_equity.to_string(),
                                    "equity": s.arcus_equity.to_string(),
                                    "freeCollateral": s.arcus_equity.to_string(),
                                    "sequenceNumber": 1
                                }),
                            ),
                            ("POST", "/v1/placeOrder") => {
                                if let Some(pair) = s.next_place_responses.pop_front() {
                                    pair
                                } else {
                                    let cid = body_json["clientId"].as_str().unwrap_or("cid");
                                    (
                                        202,
                                        json!({
                                            "orderId": format!("oid-{cid}"),
                                            "clientId": cid,
                                            "status": "ACK"
                                        }),
                                    )
                                }
                            }
                            ("POST", "/v1/cancelOrder") => {
                                if let Some(pair) = s.next_cancel_responses.pop_front() {
                                    pair
                                } else {
                                    (200, json!({ "status": "canceled" }))
                                }
                            }
                            ("POST", "/v1/cancelAllOrders") => {
                                s.cancel_all_calls += 1;
                                (200, json!({ "status": "canceled" }))
                            }
                            ("POST", "/v1/scheduleCancel") => {
                                if let Some(pair) = s.next_schedule_responses.pop_front() {
                                    pair
                                } else if body_json.get("time").is_none()
                                    || body_json["time"].is_null()
                                {
                                    s.disarm_calls += 1;
                                    if s.fail_disarm {
                                        (500, json!({ "error": "disarm failed" }))
                                    } else {
                                        (
                                            200,
                                            json!({
                                                "address": body_json["address"],
                                                "accountIndex": body_json["accountIndex"],
                                                "marketId": body_json["marketId"],
                                                "time": null,
                                                "status": "disarmed"
                                            }),
                                        )
                                    }
                                } else {
                                    s.arm_calls += 1;
                                    (
                                        200,
                                        json!({
                                            "address": body_json["address"],
                                            "accountIndex": body_json["accountIndex"],
                                            "marketId": body_json["marketId"],
                                            "time": body_json["time"],
                                            "status": "scheduled"
                                        }),
                                    )
                                }
                            }
                            ("GET", "/api/v1/orderBookOrders") => {
                                s.rh_bbo_calls += 1;
                                (500, json!({ "error": "unexpected REST BBO poll" }))
                            }
                            ("GET", "/api/v1/accountActiveOrders") => {
                                if let Some(pair) = s.next_rh_active_orders.pop_front() {
                                    pair
                                } else {
                                    let orders: Vec<serde_json::Value> = (0..s.rh_active_orders)
                                        .map(|i| json!({ "order_index": i + 1 }))
                                        .collect();
                                    (200, json!({ "code": 200, "orders": orders }))
                                }
                            }
                            ("GET", "/api/v1/account") => {
                                let sign = if s.rh_pos >= 0.0 { 1 } else { -1 };
                                (
                                    200,
                                    json!({
                                        "code": 200,
                                        "accounts": [{
                                            "index": 1,
                                            "account_type": s.rh_account_type.clone().unwrap_or(json!(0)),
                                            "collateral": s.rh_equity.to_string(),
                                            "total_asset_value": s.rh_equity.to_string(),
                                            "transaction_time": s.rh_tx_time,
                                            "positions": [{
                                                "market_id": 15,
                                                "symbol": "NVDA",
                                                "sign": sign,
                                                "position": s.rh_pos.abs().to_string(),
                                                "unrealized_pnl": "0"
                                            }]
                                        }]
                                    }),
                                )
                            }
                            ("POST", "/api/v1/sendTx") => {
                                if let Some(pair) = s.next_rh_send_tx.pop_front() {
                                    pair
                                } else {
                                    let sgn = if body_json["side"] == "buy" {
                                        1.0
                                    } else {
                                        -1.0
                                    };
                                    let q = s.rh_fill_qty_on_send;
                                    let adv_tx = s.advance_rh_tx_on_send;
                                    let bump_ms = s.rh_send_tx_bump_ms;
                                    if bump_ms > 0 {
                                        s.rh_active_orders += 1;
                                        let delayed_st = st_conn.clone();
                                        tokio::spawn(async move {
                                            tokio::time::sleep(Duration::from_millis(bump_ms))
                                                .await;
                                            let mut ds = delayed_st.lock().await;
                                            if q > 0.0 {
                                                ds.rh_pos += sgn * q;
                                            }
                                            if adv_tx {
                                                ds.rh_tx_time += 10;
                                            }
                                            ds.rh_active_orders =
                                                ds.rh_active_orders.saturating_sub(1);
                                        });
                                    } else {
                                        if q > 0.0 {
                                            s.rh_pos += sgn * q;
                                        }
                                        if adv_tx {
                                            s.rh_tx_time += 10;
                                        }
                                    }
                                    (200, json!({ "code": 200, "tx_hash": "0xrh" }))
                                }
                            }
                            _ => (404, json!({ "error": "unknown route" })),
                        }
                    };

                    let status_line = match status_code {
                        200 => "200 OK",
                        202 => "202 Accepted",
                        400 => "400 Bad Request",
                        404 => "404 Not Found",
                        405 => "405 Method Not Allowed",
                        429 => "429 Too Many Requests",
                        _ => "500 Internal Server Error",
                    };
                    let payload = resp_json.to_string();
                    let raw = format!(
                        "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                        payload.len()
                    );
                    let mut sock = reader.into_inner();
                    let _ = sock.write_all(raw.as_bytes()).await;
                });
            }
        });

        FakeVenueHandle {
            base_url: format!("http://{addr}"),
            state,
            task,
        }
    }

    struct HttpFakeVenueApi {
        base_url: String,
        http: reqwest::Client,
        arc_account: ArcusAccount,
        arc_signer: ArcusSigner,
        market_id: u16,
    }

    impl HttpFakeVenueApi {
        fn new(base_url: String) -> Self {
            let addr = "0x1111111111111111111111111111111111111111";
            let key = SigningKey::from_bytes(&[7_u8; 32]);
            Self {
                base_url,
                http: build_http_client().unwrap(),
                arc_account: ArcusAccount::new(addr, 0).unwrap(),
                arc_signer: ArcusSigner::new(key, addr, 0).unwrap(),
                market_id: 1,
            }
        }
    }

    #[async_trait]
    impl CanaryVenueApi for HttpFakeVenueApi {
        fn arcus_account(&self) -> &ArcusAccount {
            &self.arc_account
        }

        fn arcus_market_id(&self) -> u16 {
            self.market_id
        }

        async fn arcus_open_orders(&self) -> Result<Vec<ArcusOrderSnap>> {
            let resp = self
                .http
                .get(format!("{}/v1/openOrders", self.base_url))
                .send()
                .await?;
            let status = resp.status();
            let v: serde_json::Value = resp.json().await?;
            if !status.is_success() {
                bail!("HTTP {}: {}", status.as_u16(), v);
            }
            let orders: Vec<ArcusOrder> = serde_json::from_value(v["orders"].clone())?;
            Ok(orders.into_iter().map(ArcusOrderSnap::from_arcus).collect())
        }

        async fn arcus_order(&self, order_id: &str) -> Result<Option<ArcusOrderSnap>> {
            let resp = self
                .http
                .get(format!("{}/v1/order/{order_id}", self.base_url))
                .send()
                .await?;
            let status = resp.status();
            if status.as_u16() == 404 {
                return Ok(None);
            }
            let v: serde_json::Value = resp.json().await?;
            if !status.is_success() {
                bail!("HTTP {}: {}", status.as_u16(), v);
            }
            let ord: ArcusOrder = serde_json::from_value(v)?;
            Ok(Some(ArcusOrderSnap::from_arcus(ord)))
        }

        async fn arcus_order_history(&self, from_us: u64) -> Result<Vec<ArcusOrderSnap>> {
            let resp = self
                .http
                .get(format!("{}/v1/orders", self.base_url))
                .query(&[("from", from_us)])
                .send()
                .await?;
            let status = resp.status();
            let v: serde_json::Value = resp.json().await?;
            if !status.is_success() {
                bail!("HTTP {}: {}", status.as_u16(), v);
            }
            let orders: Vec<ArcusOrder> = serde_json::from_value(v["orders"].clone())?;
            Ok(orders.into_iter().map(ArcusOrderSnap::from_arcus).collect())
        }

        async fn arcus_fills(&self, window: &HistoryWindow) -> Result<Vec<ArcusFillSnap>> {
            let resp = self
                .http
                .get(format!("{}/v1/fills", self.base_url))
                .query(window)
                .send()
                .await?;
            let status = resp.status();
            let v: serde_json::Value = resp.json().await?;
            if !status.is_success() {
                bail!("HTTP {}: {}", status.as_u16(), v);
            }
            let fills: Vec<arcus::Fill> = serde_json::from_value(v["fills"].clone())?;
            Ok(fills
                .into_iter()
                .map(|f| ArcusFillSnap {
                    trade_id: f.trade_id,
                    order_id: f.order_id,
                    client_id: f.client_id,
                    market_id: f.market_id,
                    side: match f.side {
                        ArcusSide::Buy => OrderSide::Buy,
                        ArcusSide::Sell => OrderSide::Sell,
                    },
                    qty: f.size.to_f64().unwrap_or(f64::NAN),
                    price: f.price.to_f64().unwrap_or(f64::NAN),
                    fee_usd: f.fee.to_f64(),
                    created_at_us: f.created_at,
                })
                .collect())
        }

        async fn arcus_positions(&self) -> Result<f64> {
            let resp = self
                .http
                .get(format!("{}/v1/positions", self.base_url))
                .send()
                .await?;
            let status = resp.status();
            let v: serde_json::Value = resp.json().await?;
            if !status.is_success() {
                bail!("HTTP {}: {}", status.as_u16(), v);
            }
            let map: std::collections::BTreeMap<u16, arcus::Position> =
                serde_json::from_value(v["positions"].clone())?;
            Ok(map
                .get(&self.market_id)
                .map(|p| p.size.to_f64().unwrap_or(0.0))
                .unwrap_or(0.0))
        }

        async fn arcus_account_equity(&self) -> Result<f64> {
            let resp = self
                .http
                .get(format!("{}/v1/account", self.base_url))
                .send()
                .await?;
            let status = resp.status();
            let v: serde_json::Value = resp.json().await?;
            if !status.is_success() {
                bail!("HTTP {}: {}", status.as_u16(), v);
            }
            let sum: arcus::AccountSummary = serde_json::from_value(v)?;
            Ok(sum.equity.to_f64().unwrap_or(0.0))
        }

        async fn arcus_place_alo(
            &self,
            side: OrderSide,
            qty: Decimal,
            price: Decimal,
            client_id: &str,
        ) -> Result<ArcusPlaceSnap> {
            let resp = self
                .http
                .post(format!("{}/v1/placeOrder", self.base_url))
                .json(&json!({
                    "side": match side { OrderSide::Buy => "BUY", OrderSide::Sell => "SELL" },
                    "quantity": qty.to_string(),
                    "price": price.to_string(),
                    "clientId": client_id,
                }))
                .send()
                .await?;
            let code = resp.status().as_u16();
            let v: serde_json::Value = resp.json().await?;
            if code == 429 || code == 405 {
                bail!("HTTP {code}: {v}");
            }
            if code == 400 || code == 401 || code == 403 {
                return Err(ExecutionError::Rejected {
                    path: "/v1/placeOrder",
                    status: reqwest::StatusCode::from_u16(code).unwrap(),
                    message: v["error"].as_str().unwrap_or("rejected").to_owned(),
                }
                .into());
            }
            if code != 200 && code != 202 {
                return Err(ExecutionError::Uncertain {
                    path: "/v1/placeOrder",
                    message: format!("HTTP {code}: {v}"),
                }
                .into());
            }
            Ok(ArcusPlaceSnap {
                http_status: code,
                status: v["status"].as_str().unwrap_or("").to_owned(),
                order_id: v["orderId"].as_str().map(str::to_owned),
                rejection_reason: v["rejectionReason"].as_str().map(str::to_owned),
            })
        }

        async fn arcus_cancel_by_client_id(&self, client_id: &str) -> CancelRpcOutcome {
            let resp = self
                .http
                .post(format!("{}/v1/cancelOrder", self.base_url))
                .json(&json!({ "kind": "clientId", "clientId": client_id }))
                .send()
                .await;
            let Ok(resp) = resp else {
                return CancelRpcOutcome::Uncertain {
                    message: "transport error".to_owned(),
                };
            };
            let code = resp.status().as_u16();
            let v: serde_json::Value = resp.json().await.unwrap_or_else(|_| json!({}));
            if code == 429 {
                return CancelRpcOutcome::Uncertain {
                    message: format!("HTTP 429: {v}"),
                };
            }
            if code == 202 {
                return CancelRpcOutcome::Accepted202;
            }
            if code == 200 {
                return CancelRpcOutcome::GatewayTerminal {
                    status: v["status"].as_str().unwrap_or("canceled").to_owned(),
                };
            }
            let err_msg = v["error"].as_str().unwrap_or("");
            if err_msg.to_ascii_uppercase().contains("ORDER_NOT_FOUND") {
                return CancelRpcOutcome::OrderNotFound;
            }
            CancelRpcOutcome::Uncertain {
                message: format!("HTTP {code}: {v}"),
            }
        }

        async fn arcus_cancel_by_order_id(&self, order_id: &str) -> CancelRpcOutcome {
            let resp = self
                .http
                .post(format!("{}/v1/cancelOrder", self.base_url))
                .json(&json!({ "kind": "orderId", "orderId": order_id }))
                .send()
                .await;
            let Ok(resp) = resp else {
                return CancelRpcOutcome::Uncertain {
                    message: "transport error".to_owned(),
                };
            };
            let code = resp.status().as_u16();
            let v: serde_json::Value = resp.json().await.unwrap_or_else(|_| json!({}));
            if code == 429 {
                return CancelRpcOutcome::Uncertain {
                    message: format!("HTTP 429: {v}"),
                };
            }
            if code == 202 {
                return CancelRpcOutcome::Accepted202;
            }
            if code == 200 {
                return CancelRpcOutcome::GatewayTerminal {
                    status: v["status"].as_str().unwrap_or("canceled").to_owned(),
                };
            }
            let err_msg = v["error"].as_str().unwrap_or("");
            if err_msg.to_ascii_uppercase().contains("ORDER_NOT_FOUND") {
                return CancelRpcOutcome::OrderNotFound;
            }
            CancelRpcOutcome::Uncertain {
                message: format!("HTTP {code}: {v}"),
            }
        }

        async fn arcus_cancel_all(&self) -> Result<()> {
            let resp = self
                .http
                .post(format!("{}/v1/cancelAllOrders", self.base_url))
                .json(&json!({ "marketId": self.market_id }))
                .send()
                .await?;
            let status = resp.status();
            let v: serde_json::Value = resp.json().await?;
            if !status.is_success() {
                bail!("HTTP {}: {}", status.as_u16(), v);
            }
            Ok(())
        }

        async fn arcus_renew_cancel_lease(&self, lease: &mut CancelLease) -> Result<()> {
            let sent_mono = Instant::now();
            let wall_ns = u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos())?;
            let req = lease.begin_renewal(wall_ns, sent_mono)?;
            let signed = self.arc_signer.schedule_cancel(
                req.market_id(),
                Some(req.deadline_us()),
                wall_ns,
            )?;
            let resp = self
                .http
                .post(format!("{}/v1/scheduleCancel", self.base_url))
                .json(&signed.body)
                .send()
                .await?;
            let status = resp.status();
            let v: serde_json::Value = resp.json().await?;
            if !status.is_success() {
                bail!("HTTP {}: {}", status.as_u16(), v);
            }
            let receipt: arcus::ScheduledCancelReceipt = serde_json::from_value(v)?;
            let recv_ns = u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos())?;
            lease.confirm_renewal(&receipt, recv_ns, Instant::now())?;
            Ok(())
        }

        async fn arcus_disarm_cancel_lease(&self) -> Result<()> {
            let wall_ns = u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos())?;
            let signed = self
                .arc_signer
                .schedule_cancel(Some(self.market_id), None, wall_ns)?;
            let resp = self
                .http
                .post(format!("{}/v1/scheduleCancel", self.base_url))
                .json(&signed.body)
                .send()
                .await?;
            let status = resp.status();
            let v: serde_json::Value = resp.json().await?;
            if !status.is_success() {
                bail!("HTTP {}: {}", status.as_u16(), v);
            }
            ensure!(
                v["status"] == "disarmed" && v["time"].is_null(),
                "unexpected disarm receipt: {v}"
            );
            Ok(())
        }

        async fn rh_active_orders_count(&self) -> Result<usize> {
            let resp = self
                .http
                .get(format!("{}/api/v1/accountActiveOrders", self.base_url))
                .send()
                .await?;
            let status = resp.status();
            let v: serde_json::Value = resp.json().await?;
            if !status.is_success() {
                bail!("get_active_orders HTTP {}: {}", status.as_u16(), v);
            }
            Ok(v["orders"].as_array().map_or(0, Vec::len))
        }

        async fn rh_position_and_equity(&self, include_equity: bool) -> Result<RhAccountSnap> {
            let resp = self
                .http
                .get(format!("{}/api/v1/account", self.base_url))
                .send()
                .await?;
            let status = resp.status();
            let v: serde_json::Value = resp.json().await?;
            if !status.is_success() {
                bail!("get_position HTTP {}: {}", status.as_u16(), v);
            }
            let parsed: RhAccountsResp = serde_json::from_value(v)?;
            let acct = parsed
                .accounts
                .into_iter()
                .next()
                .context("missing fake RH account")?;
            let pos = acct
                .positions
                .iter()
                .find(|p| p.market_id == 15)
                .map(|p| p.position.parse::<f64>().unwrap_or(0.0) * f64::from(p.sign))
                .unwrap_or(0.0);
            let (equity_usd, account_type) = if include_equity {
                (Some(parse_rh_equity(&acct)?), acct.account_type)
            } else {
                (None, None)
            };
            Ok(RhAccountSnap {
                position: pos,
                transaction_time: (acct.transaction_time > 0).then_some(acct.transaction_time),
                equity_usd,
                account_type,
            })
        }

        async fn rh_place_ioc_hedge(
            &self,
            side: OrderSide,
            qty: f64,
            limit_price: f64,
        ) -> Result<()> {
            let resp = self
                .http
                .post(format!("{}/api/v1/sendTx", self.base_url))
                .json(&json!({
                    "side": match side { OrderSide::Buy => "buy", OrderSide::Sell => "sell" },
                    "qty": qty,
                    "price": limit_price,
                }))
                .send()
                .await?;
            let status = resp.status();
            let v: serde_json::Value = resp.json().await?;
            if !status.is_success() {
                bail!("sendTx HTTP {}: {}", status.as_u16(), v);
            }
            Ok(())
        }

        fn rh_set_max_worst_case_position(&self, _max_pos: f64) {}
    }

    #[tokio::test]
    async fn shm_mandatory_enforced_in_check_shadow_and_canary_while_replay_allowed() {
        let dir = test_dir("shm_mandatory");
        let shm_path = dir.join("bbo.shm");
        let cfg_path = dir.join("cfg.toml");
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let raw = fs::read_to_string(manifest_dir.join("examples/arcus_rh_turnover_canary.toml"))
            .unwrap();
        let no_shm = raw
            .replace("shm_enabled = true", "shm_enabled = false")
            .replace(
                "bbo_shm_path = \"/dev/shm/aleph-matrix\"",
                &format!("bbo_shm_path = \"{}\"", shm_path.display()),
            );
        fs::write(&cfg_path, &no_shm).unwrap();

        // --check, --shadow, and --canary MUST reject shm_enabled = false!
        assert!(run_check(&cfg_path).is_err());
        assert!(run_shadow(&cfg_path, 1).await.is_err());
        let mut cfg_no_shm = load_config(&cfg_path).unwrap();
        cfg_no_shm.dry_run = false;
        cfg_no_shm.live_enabled = true;
        assert!(cfg_no_shm.validate_live_canary(true).is_err());

        // --replay still works with shm_enabled = false!
        let tape = vec![TurnoverReplayEvent::Bbo {
            now_ms: 1_000,
            arc_bid: 99.98,
            arc_ask: 100.02,
            arc_bid_sz: 5.0,
            arc_ask_sz: 5.0,
            arc_recv_ms: Some(1_000),
            rh_bid: 99.99,
            rh_ask: 100.01,
            rh_bid_sz: 5.0,
            rh_ask_sz: 5.0,
            rh_recv_ms: Some(1_000),
        }];
        assert!(run_deterministic_replay(cfg_no_shm, &tape, 0.0).is_ok());

        // Now enable SHM, populate valid BBO, verify shadow emits quotes, then make SHM stale -> withdraws/cancels!
        let now_ns = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        )
        .unwrap();
        write_test_shm_file(
            &shm_path,
            1005,
            7,
            8,
            Some((99.98, 100.02, 5.0, 5.0, now_ns)),
            Some((99.99, 100.01, 5.0, 5.0, now_ns)),
        );
        let with_shm = no_shm.replace("shm_enabled = false", "shm_enabled = true");
        fs::write(&cfg_path, &with_shm).unwrap();
        let cfg_shm = load_config(&cfg_path).unwrap();
        let mut reader = ShmReader::open(&cfg_shm.bbo_shm_path, NUM_SYMBOLS).unwrap();
        let (_polls, quotes, _m) = run_shadow_loop(&cfg_shm, &mut reader, 0, async {
            tokio::time::sleep(Duration::from_millis(40)).await;
            "test_done"
        })
        .await
        .unwrap();
        assert!(
            quotes >= 2,
            "expected quotes emitted from SHM, got {quotes}"
        );

        // Overwrite SHM with stale timestamp -> zero new quotes, only defensive cancel if active!
        write_test_shm_file(
            &shm_path,
            1005,
            7,
            8,
            Some((99.98, 100.02, 5.0, 5.0, 1_000_000)),
            Some((99.99, 100.01, 5.0, 5.0, 1_000_000)),
        );
        let (_polls2, quotes2, _m2) = run_shadow_loop(&cfg_shm, &mut reader, 0, async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            "test_done"
        })
        .await
        .unwrap();
        assert_eq!(quotes2, 0, "stale SHM must block all new entries");
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn fake_venue_arcus_429_writes_shutdown_unverified_and_blocks_restart() {
        let dir = test_dir("arcus_429");
        let shm_path = dir.join("bbo.shm");
        let now_ns = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        )
        .unwrap();
        write_test_shm_file(
            &shm_path,
            1005,
            7,
            8,
            Some((99.98, 100.02, 5.0, 5.0, now_ns)),
            Some((99.99, 100.01, 5.0, 5.0, now_ns)),
        );
        let cfg = base_live_test_cfg(&dir, &shm_path);

        let mut init = FakeVenueState {
            arcus_equity: 250.0,
            rh_equity: 250.0,
            rh_tx_time: 100,
            ..Default::default()
        };
        init.next_place_responses.push_back((
            429,
            json!({ "error": "rate_limited", "reason": "ip", "retryAfterMs": 10000 }),
        ));
        let server = spawn_fake_venue(init).await;
        let api = HttpFakeVenueApi::new(server.base_url.clone());

        let err = run_canary_live_with_api(
            &cfg,
            true,
            &api,
            std::future::pending::<&'static str>(),
            CanaryLoopOptions {
                max_ticks: Some(5),
                ..Default::default()
            },
        )
        .await
        .expect_err("expected 429 rate-limit error to halt canary");
        assert!(err.to_string().contains("429"), "err={err}");

        // Must have written ShutdownUnverified and blocked restart!
        let journal_raw = fs::read_to_string(&cfg.journal_path).unwrap();
        assert!(
            journal_raw.contains("\"event\":\"shutdown_unverified\""),
            "expected ShutdownUnverified in journal:\n{journal_raw}"
        );
        let restart_err = ExecutionJournal::check_clean_restart(&cfg.journal_path).unwrap_err();
        assert!(
            restart_err.to_string().contains("dirty journal"),
            "restart_err={restart_err}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn fake_venue_rh_429_and_405_write_shutdown_unverified_and_block_restart() {
        for status_code in [429_u16, 405_u16] {
            let dir = test_dir(&format!("rh_{status_code}"));
            let shm_path = dir.join("bbo.shm");
            let now_ns = u64::try_from(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
            )
            .unwrap();
            write_test_shm_file(
                &shm_path,
                1005,
                7,
                8,
                Some((99.98, 100.02, 5.0, 5.0, now_ns)),
                Some((99.99, 100.01, 5.0, 5.0, now_ns)),
            );
            let mut cfg = base_live_test_cfg(&dir, &shm_path);
            cfg.hedge_delay_ms = 20;

            let fill_ts_us = now_ns / 1_000 + 100_000;
            let mut init = FakeVenueState {
                arcus_equity: 250.0,
                rh_equity: 250.0,
                rh_tx_time: 100,
                arcus_fills: vec![json!({
                    "tradeId": "t-rh-rl",
                    "orderId": "oid-a-0001-000000000001",
                    "clientId": "a-0001-000000000001",
                    "marketId": 1,
                    "side": "BUY",
                    "size": "1.0",
                    "price": "99.99",
                    "fee": "0",
                    "role": "MAKER",
                    "createdAt": fill_ts_us,
                })],
                ..Default::default()
            };
            init.next_rh_send_tx.push_back((
                status_code,
                json!({ "error": format!("HTTP {status_code} rate limited") }),
            ));
            let server = spawn_fake_venue(init).await;
            let api = HttpFakeVenueApi::new(server.base_url.clone());

            let err = run_canary_live_with_api(
                &cfg,
                true,
                &api,
                std::future::pending::<&'static str>(),
                CanaryLoopOptions {
                    fills_min_interval_ms: 0,
                    max_ticks: Some(20),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
            assert!(
                err.to_string().contains(&status_code.to_string()),
                "err={err}"
            );
            let st = server.state.lock().await;
            assert_eq!(st.rh_bbo_calls, 0, "RH REST BBO must NEVER be called");
            drop(st);
            let journal_raw = fs::read_to_string(&cfg.journal_path).unwrap();
            assert!(
                journal_raw.contains("\"event\":\"shutdown_unverified\""),
                "expected ShutdownUnverified in journal:\n{journal_raw}"
            );
            let restart_err = ExecutionJournal::check_clean_restart(&cfg.journal_path).unwrap_err();
            assert!(
                restart_err.to_string().contains("dirty journal"),
                "restart_err={restart_err}"
            );
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn fake_venue_cancel_lease_recovery_requires_empty_orders_and_reconciles_slots() {
        let dir = test_dir("lease_recovery");
        let shm_path = dir.join("bbo.shm");
        let now_ns = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        )
        .unwrap();
        write_test_shm_file(
            &shm_path,
            1005,
            7,
            8,
            Some((99.98, 100.02, 5.0, 5.0, now_ns)),
            Some((99.99, 100.01, 5.0, 5.0, now_ns)),
        );
        let cfg = base_live_test_cfg(&dir, &shm_path);

        // Part A: openOrders is NON-EMPTY after cancel_all -> recovery MUST fail closed!
        let init_dirty = FakeVenueState {
            arcus_equity: 250.0,
            rh_equity: 250.0,
            rh_tx_time: 100,
            arcus_open_orders: vec![json!({
                "orderId": "stuck-1",
                "clientId": "a-0001-000000000001",
                "marketId": 1,
                "side": "BUY",
                "status": "OPEN",
                "price": "99.98",
                "originalSize": "1.0",
                "remainingSize": "1.0",
                "updatedAt": now_ns / 1_000,
            })],
            ..Default::default()
        };
        let srv_dirty = spawn_fake_venue(init_dirty).await;
        let api_dirty = HttpFakeVenueApi::new(srv_dirty.base_url.clone());
        let mut journal = ExecutionJournal::open_and_check_restart(&cfg.journal_path).unwrap();
        let mut ip_bucket = IpReadBucketGuard::default();
        let mut rh_budget = LighterStandardBudget::default();
        let mut engine = ArcusRhTurnoverEngine::new(cfg.clone()).unwrap();
        let mut oms = ArcusMakerOms::new();
        let mut daily_loss =
            DailyLossGuard::open(None, cfg.daily_loss_limit_pct, 500.0, utc_day_now()).unwrap();
        let mut seen = HashSet::new();
        let mut last_fill_us = 0;
        let mut last_poll_ms = 0;
        let mut prev_tx = Some(100);
        let mut obs_eq = 500.0;
        let mut pnl_ref = 0.0;

        // `CancelLease` is not `Debug`, so `expect_err` is unavailable.
        let Err(err) = recover_cancel_lease(
            &api_dirty,
            &cfg,
            &mut ip_bucket,
            &mut rh_budget,
            &mut engine,
            &mut oms,
            &mut journal,
            &mut daily_loss,
            &mut seen,
            &mut last_fill_us,
            &mut last_poll_ms,
            &mut prev_tx,
            &mut obs_eq,
            &mut pnl_ref,
        )
        .await
        else {
            panic!("expected CancelLease recovery to reject non-empty openOrders");
        };
        assert!(err.to_string().contains("open order"), "err={err}");

        // Part B: openOrders is EMPTY -> cancels all, reconciles both legs, clears OMS/slots, renews lease!
        let init_clean = FakeVenueState {
            arcus_equity: 255.0,
            rh_equity: 245.0,
            arcus_pos: 0.5,
            rh_pos: -0.5,
            rh_tx_time: 120,
            ..Default::default()
        };
        let srv_clean = spawn_fake_venue(init_clean).await;
        let api_clean = HttpFakeVenueApi::new(srv_clean.base_url.clone());
        oms.on_place_submit(
            1,
            OrderSide::Buy,
            "a-0001-000000000001".to_owned(),
            "a-0001-000000000001".to_owned(),
            99.98,
            1.0,
            1_000,
        );
        engine
            .on_book(
                10_000,
                VenueBook {
                    bid_px: 99.98,
                    ask_px: 100.02,
                    bid_sz: 5.0,
                    ask_sz: 5.0,
                    source_ms: 10_000,
                    receipt_ms: 10_000,
                },
                VenueBook {
                    bid_px: 99.99,
                    ask_px: 100.01,
                    bid_sz: 5.0,
                    ask_sz: 5.0,
                    source_ms: 10_000,
                    receipt_ms: 10_000,
                },
            )
            .unwrap();
        assert!(engine.arc_worst_case_bounds().0 > 0.0);

        let lease = recover_cancel_lease(
            &api_clean,
            &cfg,
            &mut ip_bucket,
            &mut rh_budget,
            &mut engine,
            &mut oms,
            &mut journal,
            &mut daily_loss,
            &mut seen,
            &mut last_fill_us,
            &mut last_poll_ms,
            &mut prev_tx,
            &mut obs_eq,
            &mut pnl_ref,
        )
        .await
        .unwrap();
        assert!(lease.allows_new_exposure(Instant::now()));
        assert!(oms.is_empty());
        assert!((engine.metrics().arc_confirmed_pos - 0.5).abs() < 1e-9);
        assert!((engine.metrics().rh_confirmed_pos - (-0.5)).abs() < 1e-9);
        // Maker slot reservations cleared (worst bounds equal confirmed pos)!
        assert!((engine.arc_worst_case_bounds().0 - 0.5).abs() < 1e-9);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn fake_venue_202_cancel_order_not_found_stays_pending_until_open_and_disarms() {
        let dir = test_dir("202_onf_disarm");
        let shm_path = dir.join("bbo.shm");
        let now_ns = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        )
        .unwrap();
        write_test_shm_file(
            &shm_path,
            1005,
            7,
            8,
            Some((99.98, 100.02, 5.0, 5.0, now_ns)),
            Some((99.99, 100.01, 5.0, 5.0, now_ns)),
        );
        let cfg = base_live_test_cfg(&dir, &shm_path);

        let mut init = FakeVenueState {
            arcus_equity: 250.0,
            rh_equity: 250.0,
            rh_tx_time: 100,
            ..Default::default()
        };
        // First cancel returns 400 ORDER_NOT_FOUND (racing ahead of 202 order);
        // follow-up cancel returns 200 canceled.
        init.next_cancel_responses
            .push_back((400, json!({ "error": "ORDER_NOT_FOUND" })));
        init.next_cancel_responses
            .push_back((200, json!({ "status": "canceled" })));
        // Order lookup for oid-a-0001-000000000001 returns 404 first, then OPEN!
        init.arcus_order_lookup.insert(
            "oid-a-0001-000000000001".to_owned(),
            vec![
                (404, json!({ "error": "not found" })),
                (
                    200,
                    json!({
                        "orderId": "oid-a-0001-000000000001",
                        "clientId": "a-0001-000000000001",
                        "marketId": 1,
                        "side": "BUY",
                        "status": "OPEN",
                        "price": "99.98",
                        "originalSize": "1.0",
                        "remainingSize": "1.0",
                        "updatedAt": now_ns / 1_000,
                    }),
                ),
            ],
        );
        let server = spawn_fake_venue(init).await;
        let api = HttpFakeVenueApi::new(server.base_url.clone());

        // Tick 1: places 202 orders; Tick 2: make SHM stale to force cancel -> ORDER_NOT_FOUND ->
        // reconciliation sees 404 (stays PendingCancel) -> Tick 3: reconciliation sees OPEN & cancels!
        let shm_clone = shm_path.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            write_test_shm_file(
                &shm_clone,
                1005,
                7,
                8,
                Some((99.98, 100.02, 5.0, 5.0, 1_000_000)),
                Some((99.99, 100.01, 5.0, 5.0, 1_000_000)),
            );
        });

        run_canary_live_with_api(
            &cfg,
            true,
            &api,
            std::future::pending::<&'static str>(),
            CanaryLoopOptions {
                max_ticks: Some(8),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let st = server.state.lock().await;
        assert!(st.arm_calls >= 1);
        assert_eq!(st.disarm_calls, 1, "clean shutdown must disarm CancelLease");
        drop(st);
        ExecutionJournal::check_clean_restart(&cfg.journal_path).unwrap();

        // Also test failed disarm -> writes ShutdownUnverified and blocks restart!
        let mut init_fail_disarm = FakeVenueState {
            arcus_equity: 250.0,
            rh_equity: 250.0,
            rh_tx_time: 100,
            fail_disarm: true,
            ..Default::default()
        };
        init_fail_disarm.next_place_responses.clear();
        let srv_fail = spawn_fake_venue(init_fail_disarm).await;
        let api_fail = HttpFakeVenueApi::new(srv_fail.base_url.clone());
        let err = run_canary_live_with_api(
            &cfg,
            true,
            &api_fail,
            std::future::pending::<&'static str>(),
            CanaryLoopOptions {
                max_ticks: Some(1),
                ..Default::default()
            },
        )
        .await
        .expect_err("expected disarm failure to fail shutdown");
        assert!(err.to_string().contains("disarm"), "err={err}");
        assert!(ExecutionJournal::check_clean_restart(&cfg.journal_path).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn fake_venue_daily_loss_uses_unified_equity_and_rh_hedge_verifies_watermark() {
        // Test A: Stale RH transaction_time watermark rejects hedge verification and writes ShutdownUnverified.
        let dir = test_dir("rh_watermark");
        let shm_path = dir.join("bbo.shm");
        let now_ns = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        )
        .unwrap();
        write_test_shm_file(
            &shm_path,
            1005,
            7,
            8,
            Some((99.98, 100.02, 5.0, 5.0, now_ns)),
            Some((99.99, 100.01, 5.0, 5.0, now_ns)),
        );
        let mut cfg = base_live_test_cfg(&dir, &shm_path);
        cfg.hedge_delay_ms = 20;

        let fill_ts_us = now_ns / 1_000 + 100_000;
        let init_stale_wm = FakeVenueState {
            arcus_equity: 250.0,
            rh_equity: 250.0,
            rh_tx_time: 500,
            advance_rh_tx_on_send: false, // Watermark stays 500 (not strictly advancing)!
            rh_fill_qty_on_send: 1.0,
            arcus_fills: vec![json!({
                "tradeId": "t-wm-1",
                "orderId": "oid-1",
                "clientId": "a-0001-000000000001",
                "marketId": 1,
                "side": "BUY",
                "size": "1.0",
                "price": "99.99",
                "fee": "0",
                "role": "MAKER",
                "createdAt": fill_ts_us,
            })],
            ..Default::default()
        };
        let srv_wm = spawn_fake_venue(init_stale_wm).await;
        let api_wm = HttpFakeVenueApi::new(srv_wm.base_url.clone());
        let err_wm = run_canary_live_with_api(
            &cfg,
            true,
            &api_wm,
            std::future::pending::<&'static str>(),
            CanaryLoopOptions {
                fills_min_interval_ms: 0,
                hedge_verify_max_attempts: 2,
                hedge_verify_retry_ms: 10,
                max_ticks: Some(15),
                ..Default::default()
            },
        )
        .await
        .expect_err("expected stale RH transaction_time watermark to fail closed");
        assert!(
            err_wm.to_string().contains("transaction_time"),
            "err={err_wm}"
        );
        assert!(ExecutionJournal::check_clean_restart(&cfg.journal_path).is_err());
        let _ = fs::remove_dir_all(&dir);

        // Test B: Unified dual-leg equity baseline = arc_equity(200) + rh_equity(200) = 400 (NOT allocated_capital_usd=500),
        // and periodic refresh seeing combined drop (-30 -> 370 = -7.5% < -5%) breaches DailyLossGuard!
        let dir2 = test_dir("unified_daily_loss");
        let shm_path2 = dir2.join("bbo.shm");
        write_test_shm_file(
            &shm_path2,
            1005,
            7,
            8,
            Some((99.98, 100.02, 5.0, 5.0, now_ns)),
            Some((99.99, 100.01, 5.0, 5.0, now_ns)),
        );
        let cfg2 = base_live_test_cfg(&dir2, &shm_path2);
        let init_dl = FakeVenueState {
            arcus_equity: 200.0,
            rh_equity: 200.0,
            rh_tx_time: 100,
            ..Default::default()
        };
        let srv_dl = spawn_fake_venue(init_dl).await;
        let api_dl = HttpFakeVenueApi::new(srv_dl.base_url.clone());
        let st_clone = srv_dl.state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            let mut s = st_clone.lock().await;
            s.rh_equity = 170.0; // Unified equity drops from 400 -> 370 (-7.5% > 5% limit).
        });

        let err_dl = run_canary_live_with_api(
            &cfg2,
            true,
            &api_dl,
            std::future::pending::<&'static str>(),
            CanaryLoopOptions {
                valuation_refresh_interval_ms: 20,
                max_ticks: Some(20),
                ..Default::default()
            },
        )
        .await
        .expect_err("expected unified daily loss breach to halt canary");
        assert!(
            err_dl.to_string().contains("daily loss limit"),
            "err={err_dl}"
        );
        // Verify DailyLossGuard recorded 400.0 (unified arc+rh) as start_equity, not 500.0!
        let dl_raw: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&cfg2.daily_loss_state_path).unwrap())
                .unwrap();
        assert!((dl_raw["start_equity"].as_f64().unwrap() - 400.0).abs() < 1e-6);
        assert_eq!(dl_raw["breached"], true);
        let _ = fs::remove_dir_all(&dir2);
    }

    #[tokio::test]
    async fn fake_venue_sliding_cursor_paginates_over_50_fills() {
        let dir = test_dir("paginated_fills");
        let jpath = dir.join("journal.ndjson");
        let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
        let cfg = ArcusRhTurnoverConfig::default();
        let mut engine = ArcusRhTurnoverEngine::new(cfg).unwrap();
        let mut oms = ArcusMakerOms::new();
        let mut ip_bucket = IpReadBucketGuard::default();
        let mut seen = HashSet::new();

        let base_ts = 1_700_000_000_000_000_u64;
        let mut fills = Vec::new();
        // 1,030 fills across 2 pages (limit=1000): 1,000 older on market 99 + 30 newer on
        // market 1, so both pages are fetched and all 30 target fills fit MAX_PENDING_HEDGES=32.
        // (The live API filters by `market`; the fake does not, which also exercises the local
        // market check.)
        for i in 0..1_030_u64 {
            let market_id = if i < 1_000 { 99 } else { 1 };
            fills.push(json!({
                "tradeId": format!("tr-{i:03}"),
                "orderId": "oid-1",
                "clientId": "a-0001-000000000001",
                "marketId": market_id,
                "side": "BUY",
                "size": "0.01",
                "price": "100.0",
                "fee": "0",
                "role": "MAKER",
                "createdAt": base_ts + i * 1_000,
            }));
        }
        let server = spawn_fake_venue(FakeVenueState {
            arcus_fills: fills,
            ..Default::default()
        })
        .await;
        let api = HttpFakeVenueApi::new(server.base_url.clone());

        let mut last_fill_ts_us = base_ts;
        let mut last_poll_ms = 0_u64;
        poll_arcus_fills_paginated(
            &api,
            &mut ip_bucket,
            &mut engine,
            &mut oms,
            &mut journal,
            &mut seen,
            &mut last_fill_ts_us,
            &mut last_poll_ms,
            1_700_000_100_000,
            false,
            1_000,
            None,
        )
        .await
        .unwrap();

        assert_eq!(
            seen.len(),
            30,
            "must paginate beyond the 1,000-fill page limit"
        );
        assert_eq!(engine.metrics().passive_fills, 30);
        assert!((engine.metrics().arc_confirmed_pos - 0.30).abs() < 1e-9);
        assert_eq!(last_fill_ts_us, base_ts + 1_029 * 1_000);
        let st = server.state.lock().await;
        let fills_req_count = st
            .seen_paths
            .iter()
            .filter(|p| p.starts_with("GET /v1/fills"))
            .count();
        assert_eq!(
            fills_req_count, 2,
            "must issue 2 paginated /v1/fills requests"
        );
        drop(st);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ws_private_fills_skip_steady_state_rest_and_stream_lost_falls_back_to_rest() {
        use futures::{SinkExt, StreamExt};
        use tokio::net::TcpListener;
        use tokio_tungstenite::{accept_async, tungstenite::Message};

        let dir = test_dir("ws_private_fills");
        let shm_path = dir.join("bbo.shm");
        let now_ns = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        )
        .unwrap();
        write_test_shm_file(
            &shm_path,
            1005,
            7,
            8,
            Some((99.98, 100.02, 5.0, 5.0, now_ns)),
            Some((99.99, 100.01, 5.0, 5.0, now_ns)),
        );
        let mut cfg = base_live_test_cfg(&dir, &shm_path);
        cfg.hedge_delay_ms = 20;
        cfg.poll_interval_ms = 20;

        let server = spawn_fake_venue(FakeVenueState {
            arcus_equity: 250.0,
            rh_equity: 250.0,
            rh_tx_time: 100,
            rh_fill_qty_on_send: 1.0,
            advance_rh_tx_on_send: true,
            ..Default::default()
        })
        .await;
        let st_for_ws = server.state.clone();
        let fills_during_ws = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fills_during_ws_clone = fills_during_ws.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = listener.local_addr().unwrap();
        let ws_url = format!("ws://{ws_addr}");

        let ws_task = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let mut ws = accept_async(stream).await.unwrap();
            let _ = ws
                .send(Message::Text(
                    json!({ "type": "connected", "connection_id": "conn-test-1" })
                        .to_string()
                        .into(),
                ))
                .await;

            // Read subscribe messages (`orders`, `userFills`, `positions`, `account`).
            for _ in 0..4 {
                if let Some(Ok(Message::Text(txt))) = ws.next().await {
                    let v: serde_json::Value = serde_json::from_str(&txt).unwrap_or_default();
                    let ch = v["channel"].as_str().unwrap_or("");
                    let ack = match ch {
                        "orders" => json!({
                            "type": "subscribed",
                            "channel": "orders",
                            "contents": {
                                "isSnapshot": true,
                                "lastSequenceId": 100,
                                "openOrders": [],
                                "recentClosedOrders": []
                            }
                        }),
                        "userFills" => json!({
                            "type": "subscribed",
                            "channel": "userFills",
                            "contents": { "isSnapshot": true, "fills": [] }
                        }),
                        "positions" => json!({
                            "type": "subscribed",
                            "channel": "positions",
                            "contents": { "isSnapshot": true, "lastSequenceId": 100, "positions": {} }
                        }),
                        _ => json!({
                            "type": "subscribed",
                            "channel": "account",
                            "contents": {
                                "isSnapshot": true,
                                "accountIndex": 0,
                                "accountEquity": "250.0",
                                "freeCollateral": "250.0",
                                "netQuoteBalance": "250.0",
                                "lastSequenceId": 100
                            }
                        }),
                    };
                    let _ = ws.send(Message::Text(ack.to_string().into())).await;
                }
            }

            // Wait briefly for initial subscribe snapshots to flush through `ws_rx` and quote cycle to start,
            // then baseline REST `/v1/fills` calls before pushing WS fills.
            tokio::time::sleep(Duration::from_millis(60)).await;
            let snap_baseline = {
                let s = st_for_ws.lock().await;
                s.seen_paths
                    .iter()
                    .filter(|p| p.starts_with("GET /v1/fills"))
                    .count()
            };
            {
                let mut s = st_for_ws.lock().await;
                s.arcus_pos = 1.0;
            }
            let _ = ws
                .send(Message::Text(
                    json!({
                        "type": "channel_data",
                        "channel": "orders",
                        "isSnapshot": false,
                        "contents": [{
                            "orderId": "oid-ws-1",
                            "clientId": "a-0001-000000000001",
                            "marketId": 1,
                            "side": "BUY",
                            "status": "OPEN",
                            "timeInForce": "ALO",
                            "price": "99.99",
                            "originalSize": "1.0",
                            "remainingSize": "1.0",
                            "sequenceNumber": 101
                        }]
                    })
                    .to_string()
                    .into(),
                ))
                .await;
            let _ = ws
                .send(Message::Text(
                    json!({
                        "type": "channel_data",
                        "channel": "userFills",
                        "isSnapshot": false,
                        "contents": [{
                            "tradeId": "tr-ws-1",
                            "orderId": "oid-ws-1",
                            "clientId": "a-0001-000000000001",
                            "marketId": 1,
                            "side": "BUY",
                            "size": "1.0",
                            "price": "99.99",
                            "fee": "0",
                            "role": "MAKER",
                            "createdAt": 1_800_000_000_100_000_u64,
                            "sequenceNumber": 102
                        }]
                    })
                    .to_string()
                    .into(),
                ))
                .await;
            tokio::time::sleep(Duration::from_millis(80)).await;
            {
                let mut s = st_for_ws.lock().await;
                s.arcus_pos = 0.0;
            }
            let _ = ws
                .send(Message::Text(
                    json!({
                        "type": "channel_data",
                        "channel": "userFills",
                        "isSnapshot": false,
                        "contents": [{
                            "tradeId": "tr-ws-2",
                            "orderId": "oid-ws-2",
                            "clientId": "a-0001-000000000002",
                            "marketId": 1,
                            "side": "SELL",
                            "size": "1.0",
                            "price": "100.01",
                            "fee": "0",
                            "role": "MAKER",
                            "createdAt": 1_800_000_000_200_000_u64,
                            "sequenceNumber": 103
                        }]
                    })
                    .to_string()
                    .into(),
                ))
                .await;
            tokio::time::sleep(Duration::from_millis(120)).await;

            // Measure REST /v1/fills issued WHILE WS was open and healthy:
            let fills_now = {
                let s = st_for_ws.lock().await;
                s.seen_paths
                    .iter()
                    .filter(|p| p.starts_with("GET /v1/fills"))
                    .count()
            };
            fills_during_ws_clone.store(
                fills_now.saturating_sub(snap_baseline),
                std::sync::atomic::Ordering::SeqCst,
            );
            // Trigger StreamLost and verify runner falls back to REST /v1/fills.
            let _ = ws.close(None).await;
        });

        let api = HttpFakeVenueApi::new(server.base_url.clone());

        run_canary_live_with_api(
            &cfg,
            true,
            &api,
            std::future::pending::<&'static str>(),
            CanaryLoopOptions {
                fills_min_interval_ms: 10,
                hedge_verify_max_attempts: 2,
                hedge_verify_retry_ms: 5,
                max_ticks: Some(25),
                private_ws_enabled: true,
                private_ws_url_override: Some(ws_url),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let _ = ws_task.await;
        let steady_state_fills = fills_during_ws.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            steady_state_fills, 0,
            "steady-state REST /v1/fills polls must be 0 while ArcusPrivateWs is healthy"
        );
        let st = server.state.lock().await;
        let send_tx_count = st
            .seen_paths
            .iter()
            .filter(|p| p.starts_with("POST /api/v1/sendTx"))
            .count();
        assert!(
            send_tx_count >= 2,
            "WS Maker fills must dispatch RH IOC hedges without needing REST /v1/fills: {:?}",
            st.seen_paths
        );
        // After WS closed (StreamLost), runner must resume paginated REST /v1/fills with updated WS cursor!
        assert!(
            st.seen_paths
                .iter()
                .any(|p| p.starts_with("GET /v1/fills?from=1799999999200000")),
            "expected StreamLost fallback to resume REST /v1/fills at WS watermark, paths={:?}",
            st.seen_paths
        );
        drop(st);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rate_limited_variant_and_transmission_failed_classified_safely() {
        // P0 #1: ExecutionError::RateLimited (without literal "429" in message) must be caught.
        let rl_err: anyhow::Error = ExecutionError::RateLimited {
            path: "/v1/placeOrder",
            reason: "account_empty".to_owned(),
            retry_after_ms: Some(1_500),
            client_id: None,
            client_ids: Vec::new(),
            message: "pool exhausted".to_owned(),
        }
        .into();
        assert_eq!(classify_rate_limit_error(&rl_err), Some(Some(1_500)));

        let cancel_rl = LiveVenueApi::classify_cancel_error(
            ExecutionError::RateLimited {
                path: "/v1/cancelOrder",
                reason: "ip".to_owned(),
                retry_after_ms: Some(2_000),
                client_id: None,
                client_ids: Vec::new(),
                message: "ip rate-limited".to_owned(),
            }
            .into(),
        );
        assert!(matches!(
            cancel_rl,
            CancelRpcOutcome::RateLimited {
                retry_after_ms: Some(2_000),
                ..
            }
        ));

        let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
        let mut oms = ArcusMakerOms::new();
        oms.on_place_submit(
            9,
            OrderSide::Buy,
            "a-0001-000000000009".to_owned(),
            "i9".to_owned(),
            100.0,
            1.0,
            1_000,
        );
        let mut budget =
            ArcusThreePoolBudget::new(0, 0.0, ArcusColdStartPacerConfig::default()).unwrap();
        let err = handle_cancel_rpc_outcome(
            9,
            cancel_rl,
            None,
            Some(&mut budget),
            &mut engine,
            &mut oms,
            "test cancel",
        )
        .unwrap_err();
        assert!(err.to_string().contains("rate-limited"), "err={err}");
        assert!(engine.is_halted());
        assert!(oms.get(9).is_some(), "slot must stay reserved on 429");

        // P1 #4: ExecutionError::TransmissionFailed is classified as unsent (NOT rate-limited).
        let tx_fail: anyhow::Error = ExecutionError::TransmissionFailed {
            path: "/v1/placeOrder",
            message: "OrderTransmissionFailed".to_owned(),
        }
        .into();
        assert_eq!(classify_rate_limit_error(&tx_fail), None);
        assert!(matches!(
            tx_fail.downcast_ref::<ExecutionError>(),
            Some(ExecutionError::TransmissionFailed { .. })
        ));
    }

    #[tokio::test]
    async fn private_ws_reconnect_recovers_outage_fills_and_positions_mismatch_blocks_quotes() {
        use futures::{SinkExt, StreamExt};
        use tokio::net::TcpListener;
        use tokio_tungstenite::{accept_async, tungstenite::Message};

        // Part A: Reconnect recovers outage fill missed in FillsSnapshot even when StreamLost +
        // OrdersSnapshot + FillsSnapshot + newer FillUpdates arrive in the same batch.
        let dir = test_dir("ws_reconnect_outage");
        let shm_path = dir.join("bbo.shm");
        let now_ns = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        )
        .unwrap();
        let now_us = now_ns / 1_000;
        write_test_shm_file(
            &shm_path,
            1005,
            7,
            8,
            Some((99.98, 100.02, 5.0, 5.0, now_ns)),
            Some((99.99, 100.01, 5.0, 5.0, now_ns)),
        );
        let mut cfg = base_live_test_cfg(&dir, &shm_path);
        cfg.hedge_delay_ms = 20;
        cfg.poll_interval_ms = 15;

        let server = spawn_fake_venue(FakeVenueState {
            arcus_equity: 250.0,
            rh_equity: 250.0,
            rh_tx_time: 100,
            rh_fill_qty_on_send: 0.25,
            advance_rh_tx_on_send: true,
            ..Default::default()
        })
        .await;
        let st_for_ws = server.state.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = listener.local_addr().unwrap();
        let ws_url = format!("ws://{ws_addr}");

        let t0_us = now_us + 50_000;
        let t_outage_ws_us = t0_us + 5_000;
        let t_outage_rest_us = t0_us + 10_000;
        let t_live_after_us = t0_us + 200_000;

        let saw_nfills_500 = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_nfills_clone = saw_nfills_500.clone();

        let ws_task = tokio::spawn(async move {
            // Connection #1
            let Ok((stream1, _)) = listener.accept().await else {
                return;
            };
            let mut ws1 = accept_async(stream1).await.unwrap();
            let _ = ws1
                .send(Message::Text(
                    json!({ "type": "connected", "connection_id": "conn-1" })
                        .to_string()
                        .into(),
                ))
                .await;
            for _ in 0..4 {
                if let Some(Ok(Message::Text(txt))) = ws1.next().await {
                    let v: serde_json::Value = serde_json::from_str(&txt).unwrap_or_default();
                    let ch = v["channel"].as_str().unwrap_or("");
                    if ch == "userFills"
                        && v["nFills"].as_u64() == Some(500)
                        && v.get("snapshot").is_none()
                    {
                        saw_nfills_clone.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    let ack = match ch {
                        "orders" => json!({
                            "type": "subscribed", "channel": "orders",
                            "contents": { "isSnapshot": true, "lastSequenceId": 100, "openOrders": [], "recentClosedOrders": [] }
                        }),
                        "userFills" => json!({
                            "type": "subscribed", "channel": "userFills",
                            "contents": { "isSnapshot": true, "fills": [] }
                        }),
                        "positions" => json!({
                            "type": "subscribed", "channel": "positions",
                            "contents": { "isSnapshot": true, "lastSequenceId": 100, "positions": {} }
                        }),
                        _ => json!({
                            "type": "subscribed", "channel": "account",
                            "contents": {
                                "isSnapshot": true, "accountIndex": 0, "accountEquity": "250.0",
                                "freeCollateral": "250.0", "netQuoteBalance": "250.0", "lastSequenceId": 100
                            }
                        }),
                    };
                    let _ = ws1.send(Message::Text(ack.to_string().into())).await;
                }
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
            {
                let mut s = st_for_ws.lock().await;
                s.arcus_pos = 0.25;
                s.arcus_fills.push(json!({
                    "tradeId": "tr-before-ws",
                    "orderId": "oid-before",
                    "clientId": "a-0001-000000000001",
                    "marketId": 1,
                    "side": "BUY",
                    "size": "0.25",
                    "price": "99.99",
                    "fee": "0",
                    "role": "MAKER",
                    "createdAt": t0_us
                }));
            }
            let _ = ws1
                .send(Message::Text(
                    json!({
                        "type": "channel_data",
                        "channel": "userFills",
                        "isSnapshot": false,
                        "contents": [{
                            "tradeId": "tr-before-ws",
                            "orderId": "oid-before",
                            "clientId": "a-0001-000000000001",
                            "marketId": 1,
                            "side": "BUY",
                            "size": "0.25",
                            "price": "99.99",
                            "fee": "0",
                            "role": "MAKER",
                            "createdAt": t0_us,
                            "sequenceNumber": 101
                        }]
                    })
                    .to_string()
                    .into(),
                ))
                .await;
            tokio::time::sleep(Duration::from_millis(50)).await;

            // Inject two outage fills while disconnecting conn-1:
            // - tr-outage-ws (BUY 0.25) appears in reconnect FillsSnapshot & REST
            // - tr-outage-rest (SELL 0.25) ONLY exists in REST /v1/fills (absent from WS FillsSnapshot!)
            {
                let mut s = st_for_ws.lock().await;
                s.arcus_fills.push(json!({
                    "tradeId": "tr-outage-ws",
                    "orderId": "oid-out-ws",
                    "clientId": "a-0001-000000000002",
                    "marketId": 1,
                    "side": "BUY",
                    "size": "0.25",
                    "price": "99.99",
                    "fee": "0",
                    "role": "MAKER",
                    "createdAt": t_outage_ws_us
                }));
                s.arcus_fills.push(json!({
                    "tradeId": "tr-outage-rest",
                    "orderId": "oid-out-rest",
                    "clientId": "a-0001-000000000003",
                    "marketId": 1,
                    "side": "SELL",
                    "size": "0.25",
                    "price": "100.01",
                    "fee": "0",
                    "role": "MAKER",
                    "createdAt": t_outage_rest_us
                }));
                s.arcus_pos = 0.0;
            }
            let _ = ws1.close(None).await;
            drop(ws1);

            // Connection #2 immediately bursts snapshots + newer FillUpdates(tr-live-after)
            let Ok((stream2, _)) = listener.accept().await else {
                return;
            };
            let mut ws2 = accept_async(stream2).await.unwrap();
            let _ = ws2
                .send(Message::Text(
                    json!({ "type": "connected", "connection_id": "conn-2" })
                        .to_string()
                        .into(),
                ))
                .await;
            for _ in 0..4 {
                if let Some(Ok(Message::Text(txt))) = ws2.next().await {
                    let v: serde_json::Value = serde_json::from_str(&txt).unwrap_or_default();
                    let ch = v["channel"].as_str().unwrap_or("");
                    let ack = match ch {
                        "orders" => json!({
                            "type": "subscribed", "channel": "orders",
                            "contents": {
                                "isSnapshot": true,
                                "lastSequenceId": 110,
                                "openOrders": [],
                                "recentClosedOrders": [{
                                    "orderId": "oid-out-rest",
                                    "clientId": "a-0001-000000000003",
                                    "marketId": 1,
                                    "side": "SELL",
                                    "status": "FILLED",
                                    "timeInForce": "ALO",
                                    "price": "100.01",
                                    "originalSize": "0.25",
                                    "remainingSize": "0",
                                    "createdAt": t_outage_rest_us,
                                    "sequenceNumber": 109
                                }]
                            }
                        }),
                        "userFills" => json!({
                            "type": "subscribed", "channel": "userFills",
                            "contents": {
                                "isSnapshot": true,
                                "fills": [{
                                    "tradeId": "tr-outage-ws",
                                    "orderId": "oid-out-ws",
                                    "clientId": "a-0001-000000000002",
                                    "marketId": 1,
                                    "side": "BUY",
                                    "size": "0.25",
                                    "price": "99.99",
                                    "fee": "0",
                                    "role": "MAKER",
                                    "createdAt": t_outage_ws_us,
                                    "sequenceNumber": 108
                                }]
                            }
                        }),
                        "positions" => json!({
                            "type": "subscribed", "channel": "positions",
                            "contents": { "isSnapshot": true, "lastSequenceId": 110, "positions": {} }
                        }),
                        _ => json!({
                            "type": "subscribed", "channel": "account",
                            "contents": {
                                "isSnapshot": true, "accountIndex": 0, "accountEquity": "250.0",
                                "freeCollateral": "250.0", "netQuoteBalance": "250.0", "lastSequenceId": 110
                            }
                        }),
                    };
                    let _ = ws2.send(Message::Text(ack.to_string().into())).await;
                }
            }
            // Push newer fill right after reconnect snapshots so naive watermark advancing
            // would skip `t_outage_rest_us`.
            let _ = ws2
                .send(Message::Text(
                    json!({
                        "type": "channel_data",
                        "channel": "userFills",
                        "isSnapshot": false,
                        "contents": [{
                            "tradeId": "tr-live-after",
                            "orderId": "oid-live-after",
                            "clientId": "a-0001-000000000004",
                            "marketId": 1,
                            "side": "SELL",
                            "size": "0.25",
                            "price": "100.01",
                            "fee": "0",
                            "role": "MAKER",
                            "createdAt": t_live_after_us,
                            "sequenceNumber": 111
                        }]
                    })
                    .to_string()
                    .into(),
                ))
                .await;
            tokio::time::sleep(Duration::from_millis(500)).await;
        });

        let api = HttpFakeVenueApi::new(server.base_url.clone());
        run_canary_live_with_api(
            &cfg,
            true,
            &api,
            std::future::pending::<&'static str>(),
            CanaryLoopOptions {
                fills_min_interval_ms: 5,
                hedge_verify_initial_delay_ms: Some(0),
                hedge_verify_max_attempts: 2,
                hedge_verify_retry_ms: 5,
                max_ticks: Some(40),
                private_ws_enabled: true,
                private_ws_url_override: Some(ws_url),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let _ = ws_task.await;
        assert!(
            saw_nfills_500.load(std::sync::atomic::Ordering::SeqCst),
            "must subscribe userFills with snapshot enabled and nFills=500"
        );
        let st = server.state.lock().await;
        let send_tx_count = st
            .seen_paths
            .iter()
            .filter(|p| p.starts_with("POST /api/v1/sendTx"))
            .count();
        assert_eq!(
            send_tx_count, 4,
            "all 4 fills (tr-before-ws, tr-outage-ws, tr-outage-rest, tr-live-after) must hedge once each: {:?}",
            st.seen_paths
        );
        assert!(
            st.seen_paths.iter().any(|p| p.starts_with("GET /v1/fills")),
            "reconnect barrier must run REST /v1/fills backfill before restoring healthy state"
        );
        assert!(
            (st.rh_pos).abs() < 1e-9,
            "rh_pos={} must end flat",
            st.rh_pos
        );
        drop(st);
        let _ = fs::remove_dir_all(&dir);

        // Part B: PositionsUpdate drift blocks new RiskIncreasingEntry quotes and reconciles fail-closed.
        let dir2 = test_dir("ws_pos_drift");
        let shm2 = dir2.join("bbo.shm");
        write_test_shm_file(
            &shm2,
            1005,
            7,
            8,
            Some((99.98, 100.02, 5.0, 5.0, now_ns)),
            Some((99.99, 100.01, 5.0, 5.0, now_ns)),
        );
        let cfg2 = base_live_test_cfg(&dir2, &shm2);
        let srv2 = spawn_fake_venue(FakeVenueState {
            arcus_equity: 250.0,
            rh_equity: 250.0,
            rh_tx_time: 100,
            ..Default::default()
        })
        .await;
        let st2_ws = srv2.state.clone();
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws2_url = format!("ws://{}", listener2.local_addr().unwrap());
        let ws2_task = tokio::spawn(async move {
            let Ok((stream, _)) = listener2.accept().await else {
                return;
            };
            let mut ws = accept_async(stream).await.unwrap();
            let _ = ws
                .send(Message::Text(
                    json!({ "type": "connected", "connection_id": "conn-pos" })
                        .to_string()
                        .into(),
                ))
                .await;
            for _ in 0..4 {
                if let Some(Ok(Message::Text(txt))) = ws.next().await {
                    let v: serde_json::Value = serde_json::from_str(&txt).unwrap_or_default();
                    let ch = v["channel"].as_str().unwrap_or("");
                    let ack = match ch {
                        "orders" => json!({
                            "type": "subscribed", "channel": "orders",
                            "contents": { "isSnapshot": true, "lastSequenceId": 100, "openOrders": [], "recentClosedOrders": [] }
                        }),
                        "userFills" => json!({
                            "type": "subscribed", "channel": "userFills",
                            "contents": { "isSnapshot": true, "fills": [] }
                        }),
                        "positions" => json!({
                            "type": "subscribed", "channel": "positions",
                            "contents": { "isSnapshot": true, "lastSequenceId": 100, "positions": {} }
                        }),
                        _ => json!({
                            "type": "subscribed", "channel": "account",
                            "contents": {
                                "isSnapshot": true, "accountIndex": 0, "accountEquity": "250.0",
                                "freeCollateral": "250.0", "netQuoteBalance": "250.0", "lastSequenceId": 100
                            }
                        }),
                    };
                    let _ = ws.send(Message::Text(ack.to_string().into())).await;
                }
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
            {
                let mut s = st2_ws.lock().await;
                s.arcus_pos = 1.5; // Venue actually holds unrecorded 1.5 position!
            }
            let _ = ws
                .send(Message::Text(
                    json!({
                        "type": "channel_data",
                        "channel": "positions",
                        "isSnapshot": false,
                        "contents": {
                            "positions": [{
                                "marketId": 1,
                                "marketDisplayName": "NVDA-USD",
                                "side": "LONG",
                                "size": "1.5",
                                "sequenceNumber": 105
                            }]
                        }
                    })
                    .to_string()
                    .into(),
                ))
                .await;
            tokio::time::sleep(Duration::from_millis(400)).await;
        });

        let api2 = HttpFakeVenueApi::new(srv2.base_url.clone());
        let err = run_canary_live_with_api(
            &cfg2,
            true,
            &api2,
            std::future::pending::<&'static str>(),
            CanaryLoopOptions {
                max_ticks: Some(40),
                private_ws_enabled: true,
                private_ws_url_override: Some(ws2_url),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        let _ = ws2_task.await;
        assert!(
            err.to_string().contains("position drift"),
            "expected fail-closed position drift halt, got: {err}"
        );
        let _ = fs::remove_dir_all(&dir2);
    }

    #[tokio::test]
    async fn uncertain_pending_cancel_order_respects_25_weight_per_sec_over_5_min_simulated_clock()
    {
        let dir = test_dir("reconcile_5min_budget");
        let jpath = dir.join("journal.ndjson");
        let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
        let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
        let mut oms = ArcusMakerOms::new();
        // Uncertain never-delivered order: PendingCreate -> PendingCancel with was_ever_open=false.
        oms.on_place_submit(
            1,
            OrderSide::Buy,
            "a-0001-000000000001".to_owned(),
            "a-0001-000000000001".to_owned(),
            100.0,
            1.0,
            1_000,
        );
        oms.request_cancel(1, 1_000);

        let base_ts = 1_700_000_000_000_000_u64;
        // 50 fills on market 99 -> each `/v1/fills` page costs 20 + floor(50/20) = 22 official IP weight.
        let fills: Vec<serde_json::Value> = (0..50_u64)
            .map(|i| {
                json!({
                    "tradeId": format!("tr-m99-{i}"),
                    "orderId": "oid-m99",
                    "clientId": "c-m99",
                    "marketId": 99,
                    "side": "BUY",
                    "size": "0.01",
                    "price": "100.0",
                    "fee": "0",
                    "role": "MAKER",
                    "createdAt": base_ts + i * 1_000,
                })
            })
            .collect();
        let server = spawn_fake_venue(FakeVenueState {
            arcus_fills: fills,
            ..Default::default()
        })
        .await;
        let api = HttpFakeVenueApi::new(server.base_url.clone());

        let mut ip_bucket = IpReadBucketGuard::new(1_500, 25, 10_000, 1).unwrap();
        let mut seen = HashSet::new();
        let mut last_fill_ts_us = base_ts + 49 * 1_000;
        let mut last_poll_ms = 0_u64;

        let start_ms = 10_000_u64;
        let end_ms = start_ms + 300_000;
        let mut now_ms = start_ms;
        let mut halted = None;
        while now_ms <= end_ms {
            if let Err(err) = reconcile_pending_maker_orders(
                &api,
                &mut ip_bucket,
                &mut engine,
                &mut oms,
                &mut journal,
                &mut seen,
                &mut last_fill_ts_us,
                &mut last_poll_ms,
                false,
                now_ms,
                2_000_000,
            )
            .await
            {
                halted = Some((err, now_ms));
                break;
            }
            now_ms += 100;
        }

        // No `order_id`, absent from openOrders, and no `/v1/orders` row by `clientId`: there is
        // no authoritative evidence, so the canary fails closed instead of backing off forever.
        let (err, halted_at_ms) = halted.expect("an unresolvable uncertain placement must halt");
        assert!(
            err.to_string().contains("without authoritative evidence"),
            "err={err}"
        );
        assert!(engine.is_halted());
        let ord = oms
            .get(1)
            .expect("the reservation is kept through the halt");
        assert_eq!(ord.state, MakerOrderState::PendingCancel);
        assert_eq!(
            ord.unresolved_evidence_rounds,
            MAX_UNRESOLVED_EVIDENCE_ROUNDS
        );
        let elapsed_s = (halted_at_ms - start_ms) / 1_000 + 1;

        let st = server.state.lock().await;
        let count = |prefix: &str| {
            st.seen_paths
                .iter()
                .filter(|p| p.starts_with(prefix))
                .count()
        };
        let fills_calls = count("GET /v1/fills");
        let open_orders_calls = count("GET /v1/openOrders");
        let history_calls = count("GET /v1/orders");
        let order_calls = count("GET /v1/order/");
        // Official weights: openOrders 20 + floor(0/50), orders 20 + floor(0/20), order 2.
        let official_total_weight =
            fills_calls * 70 + open_orders_calls * 20 + history_calls * 20 + order_calls * 2;
        assert!(
            official_total_weight as u64 <= 25 * elapsed_s,
            "official weight {official_total_weight} exceeded the {elapsed_s}s budget"
        );
        assert_eq!(
            open_orders_calls as u32, MAX_UNRESOLVED_EVIDENCE_ROUNDS,
            "one openOrders read per backed-off round"
        );
        assert_eq!(
            history_calls, open_orders_calls,
            "one history read per round"
        );
        assert_eq!(order_calls, 0, "no order_id to look up");
        assert_eq!(fills_calls, 0, "no terminal evidence, so no backfill");
        assert!(ip_bucket.available_tokens(halted_at_ms) > 1_400);
        drop(st);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rh_hedge_verification_clears_300ms_speed_bump_and_handles_zero_fill_ioc() {
        let dir = test_dir("rh_300ms_bump");
        let shm_path = dir.join("bbo.shm");
        let now_ns = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        )
        .unwrap();
        let now_us = now_ns / 1_000;
        write_test_shm_file(
            &shm_path,
            1005,
            7,
            8,
            Some((99.98, 100.02, 5.0, 5.0, now_ns)),
            Some((99.99, 100.01, 5.0, 5.0, now_ns)),
        );
        let mut cfg = base_live_test_cfg(&dir, &shm_path);
        cfg.hedge_delay_ms = 330; // Exact production Lighter-RH speed bump + margin default.

        // Subtest A: 300ms async bump after sendTx -> default CanaryLoopOptions succeeds in 1 poll.
        let fill_ts_us = now_us + 10_000;
        let srv_fill = spawn_fake_venue(FakeVenueState {
            arcus_equity: 250.0,
            rh_equity: 250.0,
            rh_tx_time: 100,
            rh_fill_qty_on_send: 1.0,
            advance_rh_tx_on_send: true,
            rh_send_tx_bump_ms: 300,
            arcus_fills: vec![json!({
                "tradeId": "tr-bump-1",
                "orderId": "oid-bump-1",
                "clientId": "a-0001-000000000001",
                "marketId": 1,
                "side": "BUY",
                "size": "1.0",
                "price": "99.99",
                "fee": "0",
                "role": "MAKER",
                "createdAt": fill_ts_us,
            })],
            ..Default::default()
        })
        .await;
        let api_fill = HttpFakeVenueApi::new(srv_fill.base_url.clone());

        let jpath = dir.join("j_a.ndjson");
        let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
        let mut engine = ArcusRhTurnoverEngine::new(cfg.clone()).unwrap();
        engine
            .on_passive_fill(1_000, OrderSide::Buy, None, 1.0, 99.99)
            .unwrap();
        let step = engine
            .on_book(
                1_400,
                VenueBook {
                    bid_px: 99.98,
                    ask_px: 100.02,
                    bid_sz: 5.0,
                    ask_sz: 5.0,
                    source_ms: 1_400,
                    receipt_ms: 1_400,
                },
                VenueBook {
                    bid_px: 99.99,
                    ask_px: 100.01,
                    bid_sz: 5.0,
                    ask_sz: 5.0,
                    source_ms: 1_400,
                    receipt_ms: 1_400,
                },
            )
            .unwrap();
        let dispatch = step.hedge_dispatch.expect("due hedge dispatch");
        let mut rh_budget = LighterStandardBudget::default();
        let mut prev_pos = 0.0;
        let mut prev_tx = Some(100);
        let mut unverified_zero = false;
        let mut recheck_at = None;
        verify_rh_hedge_fill(
            &api_fill,
            &cfg,
            &mut rh_budget,
            &mut engine,
            &mut journal,
            dispatch,
            1.0,
            100.06,
            "rh-test-fill".to_owned(),
            &mut prev_pos,
            &mut prev_tx,
            &mut unverified_zero,
            &mut recheck_at,
            &CanaryLoopOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(engine.metrics().hedges_completed, 1);
        assert!((engine.metrics().rh_confirmed_pos - (-1.0)).abs() < 1e-9);
        {
            let st = srv_fill.state.lock().await;
            let active_polls = st
                .seen_paths
                .iter()
                .filter(|p| p.starts_with("GET /api/v1/accountActiveOrders"))
                .count();
            assert_eq!(
                active_polls, 1,
                "waiting hedge_delay_ms=330 before first poll must settle in 1 attempt: {:?}",
                st.seen_paths
            );
        }

        // Subtest B: Clean zero-fill IOC (300ms bump, empty active orders, unchanged pos & tx_time).
        let srv_zero = spawn_fake_venue(FakeVenueState {
            arcus_equity: 250.0,
            rh_equity: 250.0,
            rh_tx_time: 100,
            rh_fill_qty_on_send: 0.0,
            advance_rh_tx_on_send: false,
            rh_send_tx_bump_ms: 300,
            ..Default::default()
        })
        .await;
        let api_zero = HttpFakeVenueApi::new(srv_zero.base_url.clone());
        let mut engine_zero = ArcusRhTurnoverEngine::new(cfg.clone()).unwrap();
        engine_zero
            .on_passive_fill(2_000, OrderSide::Buy, None, 1.0, 99.99)
            .unwrap();
        let step_zero = engine_zero
            .on_book(
                2_400,
                VenueBook {
                    bid_px: 99.98,
                    ask_px: 100.02,
                    bid_sz: 5.0,
                    ask_sz: 5.0,
                    source_ms: 2_400,
                    receipt_ms: 2_400,
                },
                VenueBook {
                    bid_px: 99.99,
                    ask_px: 100.01,
                    bid_sz: 5.0,
                    ask_sz: 5.0,
                    source_ms: 2_400,
                    receipt_ms: 2_400,
                },
            )
            .unwrap();
        let dispatch_zero = step_zero.hedge_dispatch.expect("due zero-fill hedge");
        let mut rh_budget_zero = LighterStandardBudget::default();
        let mut prev_pos_zero = 0.0;
        let mut prev_tx_zero = Some(100);
        let mut unverified_zero = false;
        let mut recheck_zero = None;
        verify_rh_hedge_fill(
            &api_zero,
            &cfg,
            &mut rh_budget_zero,
            &mut engine_zero,
            &mut journal,
            dispatch_zero,
            1.0,
            100.06,
            "rh-test-zero".to_owned(),
            &mut prev_pos_zero,
            &mut prev_tx_zero,
            &mut unverified_zero,
            &mut recheck_zero,
            &CanaryLoopOptions {
                hedge_verify_max_attempts: 2,
                hedge_verify_retry_ms: 20,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(unverified_zero);
        assert_eq!(engine_zero.metrics().hedges_completed, 0);
        assert_eq!(engine_zero.metrics().orphan_retries, 1);

        // Subtest C (P2): Exhausted RH hard cap (60/min) aborts verification via admit_within_hard_cap.
        let mut rh_budget_cap = LighterStandardBudget::default();
        rh_budget_cap.record_dispatch(unix_ms().unwrap(), 60);
        let mut engine_cap = ArcusRhTurnoverEngine::new(cfg.clone()).unwrap();
        engine_cap
            .on_passive_fill(3_000, OrderSide::Buy, None, 1.0, 99.99)
            .unwrap();
        let step_cap = engine_cap
            .on_book(
                3_400,
                VenueBook {
                    bid_px: 99.98,
                    ask_px: 100.02,
                    bid_sz: 5.0,
                    ask_sz: 5.0,
                    source_ms: 3_400,
                    receipt_ms: 3_400,
                },
                VenueBook {
                    bid_px: 99.99,
                    ask_px: 100.01,
                    bid_sz: 5.0,
                    ask_sz: 5.0,
                    source_ms: 3_400,
                    receipt_ms: 3_400,
                },
            )
            .unwrap();
        let dispatch_cap = step_cap.hedge_dispatch.expect("due cap hedge");
        let mut prev_pos_cap = 0.0;
        let mut prev_tx_cap = Some(100);
        let mut unverified_cap = false;
        let mut recheck_cap = None;
        let err = verify_rh_hedge_fill(
            &api_zero,
            &cfg,
            &mut rh_budget_cap,
            &mut engine_cap,
            &mut journal,
            dispatch_cap,
            1.0,
            100.06,
            "rh-test-cap".to_owned(),
            &mut prev_pos_cap,
            &mut prev_tx_cap,
            &mut unverified_cap,
            &mut recheck_cap,
            &CanaryLoopOptions {
                hedge_verify_initial_delay_ms: Some(0),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("hard-cap"),
            "expected hard-cap block on verification, got: {err}"
        );
        assert!(engine_cap.is_halted());
        let _ = fs::remove_dir_all(&dir);
    }

    /// Book pair that makes any queued hedge due at `at_ms`.
    fn due_books(at_ms: u64) -> (VenueBook, VenueBook) {
        (
            VenueBook {
                bid_px: 99.98,
                ask_px: 100.02,
                bid_sz: 5.0,
                ask_sz: 5.0,
                source_ms: at_ms,
                receipt_ms: at_ms,
            },
            VenueBook {
                bid_px: 99.99,
                ask_px: 100.01,
                bid_sz: 5.0,
                ask_sz: 5.0,
                source_ms: at_ms,
                receipt_ms: at_ms,
            },
        )
    }

    #[tokio::test]
    async fn rh_hedge_overfill_halts_instead_of_clamping() {
        let dir = test_dir("rh_overfill");
        let shm_path = dir.join("bbo.shm");
        let mut cfg = base_live_test_cfg(&dir, &shm_path);
        cfg.hedge_delay_ms = 20;
        // Venue fills 2.0 for a 1.0 IOC (e.g. an earlier IOC filled late on the same account).
        let srv = spawn_fake_venue(FakeVenueState {
            rh_tx_time: 100,
            rh_fill_qty_on_send: 2.0,
            advance_rh_tx_on_send: true,
            ..Default::default()
        })
        .await;
        let api = HttpFakeVenueApi::new(srv.base_url.clone());
        let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
        let mut engine = ArcusRhTurnoverEngine::new(cfg.clone()).unwrap();
        engine
            .on_passive_fill(1_000, OrderSide::Buy, None, 1.0, 99.99)
            .unwrap();
        let (a, r) = due_books(1_100);
        let dispatch = engine.on_book(1_100, a, r).unwrap().hedge_dispatch.unwrap();
        let mut rh_budget = LighterStandardBudget::default();
        let mut prev_pos = 0.0;
        let mut prev_tx = Some(100);
        let mut unverified_zero = false;
        let mut recheck_at = None;
        let err = verify_rh_hedge_fill(
            &api,
            &cfg,
            &mut rh_budget,
            &mut engine,
            &mut journal,
            dispatch,
            1.0,
            100.06,
            "rh-overfill".to_owned(),
            &mut prev_pos,
            &mut prev_tx,
            &mut unverified_zero,
            &mut recheck_at,
            &CanaryLoopOptions {
                hedge_verify_initial_delay_ms: Some(0),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("outside hedge bounds"), "{err}");
        assert!(engine.is_halted());
        // The over-fill is not absorbed into the tracked RH position.
        assert!(prev_pos.abs() < 1e-12);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rh_retry_hedge_halts_on_late_fill_of_zero_fill_ioc() {
        let dir = test_dir("rh_late_fill");
        let shm_path = dir.join("bbo.shm");
        let mut cfg = base_live_test_cfg(&dir, &shm_path);
        cfg.hedge_delay_ms = 20;
        let srv = spawn_fake_venue(FakeVenueState {
            rh_tx_time: 100,
            rh_fill_qty_on_send: 0.0,
            advance_rh_tx_on_send: false,
            ..Default::default()
        })
        .await;
        let api = HttpFakeVenueApi::new(srv.base_url.clone());
        let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
        let mut engine = ArcusRhTurnoverEngine::new(cfg.clone()).unwrap();
        engine
            .on_passive_fill(1_000, OrderSide::Buy, None, 1.0, 99.99)
            .unwrap();
        let (a, r) = due_books(1_100);
        let first = engine.on_book(1_100, a, r).unwrap().hedge_dispatch.unwrap();
        let mut rh_budget = LighterStandardBudget::default();
        let mut prev_pos = 0.0;
        let mut prev_tx = Some(100);
        let mut unverified_zero = false;
        let mut recheck_at = None;
        let opts = CanaryLoopOptions {
            hedge_verify_initial_delay_ms: Some(0),
            hedge_verify_max_attempts: 1,
            ..Default::default()
        };
        // Lagging snapshot: empty active orders, unchanged position -> zero-fill branch, retry queued.
        verify_rh_hedge_fill(
            &api,
            &cfg,
            &mut rh_budget,
            &mut engine,
            &mut journal,
            first,
            1.0,
            100.06,
            "rh-first".to_owned(),
            &mut prev_pos,
            &mut prev_tx,
            &mut unverified_zero,
            &mut recheck_at,
            &opts,
        )
        .await
        .unwrap();
        assert_eq!(engine.metrics().orphan_retries, 1);
        assert!(unverified_zero);

        // The first IOC's fill now shows up on the venue.
        srv.state.lock().await.rh_pos = -1.0;
        // `on_hedge_complete` advanced the engine clock to wall time; the retry is due after
        // `hedge_delay_ms`.
        let t_retry = unix_ms().unwrap() + cfg.hedge_delay_ms + 1;
        let (a, r) = due_books(t_retry);
        let retry = engine
            .on_book(t_retry, a, r)
            .unwrap()
            .hedge_dispatch
            .unwrap();
        assert!(retry.retry_attempt > 0);
        let sends_before = srv
            .state
            .lock()
            .await
            .seen_paths
            .iter()
            .filter(|p| p.starts_with("POST /api/v1/sendTx"))
            .count();
        let err = verify_rh_hedge_fill(
            &api,
            &cfg,
            &mut rh_budget,
            &mut engine,
            &mut journal,
            retry,
            1.0,
            100.06,
            "rh-retry".to_owned(),
            &mut prev_pos,
            &mut prev_tx,
            &mut unverified_zero,
            &mut recheck_at,
            &opts,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("late fill"), "{err}");
        assert!(engine.is_halted());
        let sends_after = srv
            .state
            .lock()
            .await
            .seen_paths
            .iter()
            .filter(|p| p.starts_with("POST /api/v1/sendTx"))
            .count();
        assert_eq!(sends_after, sends_before, "retry IOC must not be sent");
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn venue_filled_order_without_fill_keeps_reservation_then_halts() {
        let dir = test_dir("filled_no_fill");
        let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
        let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
        let mut oms = ArcusMakerOms::new();
        let cid = "a-0001-000000000001";
        oms.on_place_submit(
            1,
            OrderSide::Buy,
            cid.to_owned(),
            cid.to_owned(),
            100.0,
            1.0,
            1_000,
        );
        oms.on_place_receipt(1, 202, Some("oid-f1".to_owned()), "ACK");
        oms.set_order_id(1, "oid-f1");
        assert!(oms.on_venue_terminal(1, "FILLED", None, 0).is_none());

        let mut init = FakeVenueState::default();
        init.arcus_order_lookup.insert(
            "oid-f1".to_owned(),
            vec![(
                200,
                json!({
                    "orderId": "oid-f1",
                    "clientId": cid,
                    "marketId": 1,
                    "side": "BUY",
                    "status": "FILLED",
                    "price": "100.0",
                    "originalSize": "1.0",
                    "remainingSize": "0",
                    "updatedAt": 1,
                }),
            )],
        );
        // `/v1/fills` lags: no matching fill.
        let srv = spawn_fake_venue(init).await;
        let api = HttpFakeVenueApi::new(srv.base_url.clone());
        let mut ip_bucket = IpReadBucketGuard::default();
        let mut seen = HashSet::new();
        let mut last_fill_ts_us = 1_700_000_000_000_000_u64;
        let mut last_poll_ms = 0_u64;

        let mut now_ms = 10_000_u64;
        let mut halted = None;
        for _ in 0..(MAX_UNAPPLIED_TERMINAL_FILL_ROUNDS + 2) {
            match reconcile_pending_maker_orders(
                &api,
                &mut ip_bucket,
                &mut engine,
                &mut oms,
                &mut journal,
                &mut seen,
                &mut last_fill_ts_us,
                &mut last_poll_ms,
                true,
                now_ms,
                2_000_000,
            )
            .await
            {
                Ok(()) => {
                    assert!(
                        oms.get(1).is_some(),
                        "FILLED without a fill must not release"
                    );
                }
                Err(err) => {
                    halted = Some(err);
                    break;
                }
            }
            now_ms += 1_000;
        }
        let err = halted.expect("must fail closed when the fill never appears");
        assert!(err.to_string().contains("has applied only 0"), "{err}");
        assert!(engine.is_halted());
        assert!(oms.get(1).is_some());
        assert_eq!(engine.metrics().passive_fills, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn venue_filled_order_releases_after_late_fill_is_applied() {
        let dir = test_dir("filled_late_fill");
        let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
        let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
        let mut oms = ArcusMakerOms::new();
        let cid = "a-0001-000000000001";
        oms.on_place_submit(
            1,
            OrderSide::Buy,
            cid.to_owned(),
            cid.to_owned(),
            100.0,
            1.0,
            1_000,
        );
        oms.on_place_receipt(1, 202, Some("oid-f2".to_owned()), "ACK");
        oms.set_order_id(1, "oid-f2");
        assert!(oms.on_venue_terminal(1, "FILLED", None, 0).is_none());
        let mut init = FakeVenueState::default();
        init.arcus_order_lookup.insert(
            "oid-f2".to_owned(),
            vec![(
                200,
                json!({
                    "orderId": "oid-f2", "clientId": cid, "marketId": 1, "side": "BUY",
                    "status": "FILLED", "price": "100.0", "originalSize": "1.0",
                    "remainingSize": "0", "updatedAt": 1,
                }),
            )],
        );
        let srv = spawn_fake_venue(init).await;
        let api = HttpFakeVenueApi::new(srv.base_url.clone());
        let mut ip_bucket = IpReadBucketGuard::default();
        let mut seen = HashSet::new();
        let base_us = 1_700_000_000_000_000_u64;
        let mut last_fill_ts_us = base_us;
        let mut last_poll_ms = 0_u64;

        reconcile_pending_maker_orders(
            &api,
            &mut ip_bucket,
            &mut engine,
            &mut oms,
            &mut journal,
            &mut seen,
            &mut last_fill_ts_us,
            &mut last_poll_ms,
            true,
            10_000,
            2_000_000,
        )
        .await
        .unwrap();
        assert!(oms.get(1).is_some());

        srv.state.lock().await.arcus_fills.push(json!({
            "tradeId": "tr-late", "orderId": "oid-f2", "clientId": cid, "marketId": 1,
            "side": "BUY", "size": "1.0", "price": "100.0", "fee": "0", "role": "MAKER",
            "createdAt": base_us + 5_000,
        }));
        reconcile_pending_maker_orders(
            &api,
            &mut ip_bucket,
            &mut engine,
            &mut oms,
            &mut journal,
            &mut seen,
            &mut last_fill_ts_us,
            &mut last_poll_ms,
            true,
            11_000,
            2_000_000,
        )
        .await
        .unwrap();
        assert!(oms.is_empty(), "fill path releases the order");
        assert_eq!(engine.metrics().passive_fills, 1);
        assert!((engine.metrics().arc_confirmed_pos - 1.0).abs() < 1e-9);
        assert!(!engine.is_halted());
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn underfunded_reconcile_round_keeps_pending_cancel_and_sends_nothing() {
        let dir = test_dir("pc_no_direct");
        let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
        let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
        let mut oms = ArcusMakerOms::new();
        let cid = "a-0001-000000000001";
        oms.on_place_submit(
            1,
            OrderSide::Buy,
            cid.to_owned(),
            cid.to_owned(),
            100.0,
            1.0,
            1_000,
        );
        oms.on_place_receipt(1, 200, Some("oid-pc".to_owned()), "OPEN");
        oms.request_cancel(1, 1_000);
        let srv = spawn_fake_venue(FakeVenueState::default()).await;
        let api = HttpFakeVenueApi::new(srv.base_url.clone());
        // Enough for openOrders and `/v1/order`, not for the backfill a release needs. The round
        // must not start: lookups alone would drain the bucket without ever releasing. (Absence
        // with a skipped lookup is covered by the OMS test
        // `absence_from_open_orders_is_terminal_only_after_a_direct_lookup`.)
        let mut ip_bucket = drained_ip_bucket(
            ARCUS_IP_WEIGHT_OPEN_ORDERS_BASE + ARCUS_IP_WEIGHT_ORDER + 1,
            5_000,
        );
        let mut seen = HashSet::new();
        let mut last_fill_ts_us = 1_700_000_000_000_000_u64;
        let mut last_poll_ms = 0_u64;
        reconcile_pending_maker_orders(
            &api,
            &mut ip_bucket,
            &mut engine,
            &mut oms,
            &mut journal,
            &mut seen,
            &mut last_fill_ts_us,
            &mut last_poll_ms,
            false,
            5_000,
            2_000_000,
        )
        .await
        .unwrap();
        let ord = oms
            .get(1)
            .expect("an unfunded round must keep the reservation");
        assert_eq!(ord.state, MakerOrderState::PendingCancel);
        assert_eq!(ord.budget_deferred_since_ms, Some(5_000));
        assert!(
            srv.state.lock().await.seen_paths.is_empty(),
            "an unfunded round must send no request"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn underfunded_fills_backfill_defers_without_reading_or_moving_watermark() {
        let dir = test_dir("fills_deferred");
        let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
        let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
        let mut oms = ArcusMakerOms::new();
        let base_ts = 1_700_000_000_000_000_u64;
        // 60 fills on another market: two pages. A bucket that cannot fund the worst-case
        // window must not start, because a poll that stops part way has nothing to report.
        let fills: Vec<serde_json::Value> = (0..60_u64)
            .map(|i| {
                json!({
                    "tradeId": format!("tr-{i:03}"), "orderId": "oid-x", "clientId": "c-x",
                    "marketId": 99, "side": "BUY", "size": "0.01", "price": "100.0",
                    "fee": "0", "role": "MAKER", "createdAt": base_ts + i * 1_000,
                })
            })
            .collect();
        let srv = spawn_fake_venue(FakeVenueState {
            arcus_fills: fills,
            ..Default::default()
        })
        .await;
        let api = HttpFakeVenueApi::new(srv.base_url.clone());
        let mut ip_bucket = drained_ip_bucket(FILLS_BACKFILL_MAX_WEIGHT - 1, 1_000);
        let mut seen = HashSet::new();
        let mut last_fill_ts_us = base_ts;
        let mut last_poll_ms = 0_u64;
        let out = poll_arcus_fills_paginated(
            &api,
            &mut ip_bucket,
            &mut engine,
            &mut oms,
            &mut journal,
            &mut seen,
            &mut last_fill_ts_us,
            &mut last_poll_ms,
            1_000,
            true,
            0,
            None,
        )
        .await
        .unwrap();
        assert_eq!(out, FillsPollOutcome::Deferred);
        assert_eq!(
            last_fill_ts_us, base_ts,
            "a deferred poll must not move the watermark"
        );
        assert_eq!(last_poll_ms, 0, "a deferred poll is not a poll");
        assert!(seen.is_empty());
        assert!(
            !srv.state
                .lock()
                .await
                .seen_paths
                .iter()
                .any(|p| p.starts_with("GET /v1/fills")),
            "a deferred poll must not spend IP weight on a partial read"
        );

        // With budget, the same window completes and the watermark advances.
        let mut big_bucket = IpReadBucketGuard::default();
        let out = poll_arcus_fills_paginated(
            &api,
            &mut big_bucket,
            &mut engine,
            &mut oms,
            &mut journal,
            &mut seen,
            &mut last_fill_ts_us,
            &mut last_poll_ms,
            2_000,
            true,
            0,
            None,
        )
        .await
        .unwrap();
        assert_eq!(out, FillsPollOutcome::Complete);
        assert_eq!(last_fill_ts_us, base_ts + 59 * 1_000);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn venue_filled_order_with_404_direct_lookup_never_releases_as_canceled() {
        // Test A: `PendingCancel` + `was_ever_open = true` + `venue_filled_at_ms = Some(...)`
        // when `/v1/order/{id}` returns 404 MUST NOT release as `"canceled"`.
        // Test B: `Open` + `venue_filled_at_ms = Some(...)` when `/v1/order/{id}` returns 404
        // MUST NOT fall into infinite `NoChange` backoff; both halt after 10 rounds.
        for use_pending_cancel in [true, false] {
            let dir = test_dir(if use_pending_cancel {
                "filled_404_pc"
            } else {
                "filled_404_open"
            });
            let mut journal =
                ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
            let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
            let mut oms = ArcusMakerOms::new();
            let cid = "a-0001-000000000001";
            oms.on_place_submit(
                1,
                OrderSide::Buy,
                cid.to_owned(),
                cid.to_owned(),
                100.0,
                1.0,
                1_000,
            );
            oms.on_place_receipt(1, 200, Some("oid-404".to_owned()), "OPEN");
            if use_pending_cancel {
                oms.request_cancel(1, 1_100);
            }
            oms.set_order_id(1, "oid-404");
            assert!(oms.on_venue_terminal(1, "FILLED", None, 0).is_none());

            // Empty `arcus_order_lookup` -> `/v1/order/oid-404` returns 404 Not Found.
            let srv = spawn_fake_venue(FakeVenueState::default()).await;
            let api = HttpFakeVenueApi::new(srv.base_url.clone());
            let mut ip_bucket = IpReadBucketGuard::default();
            let mut seen = HashSet::new();
            let mut last_fill_ts_us = 1_700_000_000_000_000_u64;
            let mut last_poll_ms = 0_u64;

            let mut now_ms = 10_000_u64;
            let mut halted = None;
            for _ in 0..(MAX_UNAPPLIED_TERMINAL_FILL_ROUNDS + 2) {
                match reconcile_pending_maker_orders(
                    &api,
                    &mut ip_bucket,
                    &mut engine,
                    &mut oms,
                    &mut journal,
                    &mut seen,
                    &mut last_fill_ts_us,
                    &mut last_poll_ms,
                    true,
                    now_ms,
                    2_000_000,
                )
                .await
                {
                    Ok(()) => {
                        assert!(
                            oms.get(1).is_some(),
                            "404 direct lookup on known FILLED order must preserve slot"
                        );
                        assert!(
                            oms.get(1).unwrap().unapplied_fill_attempts >= 1,
                            "Open/PendingCancel 404 on FILLED order must increment unapplied_fill_attempts (not infinite NoChange backoff)"
                        );
                    }
                    Err(err) => {
                        halted = Some(err);
                        break;
                    }
                }
                now_ms += 1_000;
            }
            let err = halted.expect("known FILLED 404 order must fail closed after 10 rounds");
            assert!(err.to_string().contains("has applied only 0"), "{err}");
            assert!(engine.is_halted());
            assert!(oms.get(1).is_some());
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn rh_zero_fill_flag_blocks_opposite_side_new_hedge_and_advances_tx_time_on_precheck() {
        let dir = test_dir("rh_zero_opp_hedge");
        let shm_path = dir.join("bbo.shm");
        let mut cfg = base_live_test_cfg(&dir, &shm_path);
        cfg.hedge_delay_ms = 20;

        // Part A: Unverified zero-fill on Buy -> late fill on venue -> unrelated opposite-side
        // `retry_attempt == 0` Sell hedge must still trigger pre-send check and halt WITHOUT sendTx.
        let srv = spawn_fake_venue(FakeVenueState {
            rh_tx_time: 100,
            rh_fill_qty_on_send: 0.0,
            advance_rh_tx_on_send: false,
            ..Default::default()
        })
        .await;
        let api = HttpFakeVenueApi::new(srv.base_url.clone());
        let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
        let mut engine = ArcusRhTurnoverEngine::new(cfg.clone()).unwrap();
        engine
            .on_passive_fill(1_000, OrderSide::Buy, None, 1.0, 99.99)
            .unwrap();
        let (a, r) = due_books(1_100);
        let h1 = engine.on_book(1_100, a, r).unwrap().hedge_dispatch.unwrap();
        assert_eq!(h1.retry_attempt, 0);

        let mut rh_budget = LighterStandardBudget::default();
        let mut prev_pos = 0.0;
        let mut prev_tx = Some(100);
        let mut unverified_zero = false;
        let mut recheck_at = None;
        let opts = CanaryLoopOptions {
            hedge_verify_initial_delay_ms: Some(0),
            hedge_verify_max_attempts: 1,
            ..Default::default()
        };
        verify_rh_hedge_fill(
            &api,
            &cfg,
            &mut rh_budget,
            &mut engine,
            &mut journal,
            h1,
            1.0,
            100.06,
            "rh-z1".to_owned(),
            &mut prev_pos,
            &mut prev_tx,
            &mut unverified_zero,
            &mut recheck_at,
            &opts,
        )
        .await
        .unwrap();
        assert!(unverified_zero);
        assert!(recheck_at.is_some());

        // Late fill lands on venue BEFORE opposite-side fill arrives; an unrelated Sell-side Arcus
        // fill creates an earlier/new `retry_attempt == 0` BUY hedge dispatch.
        {
            let mut s = srv.state.lock().await;
            s.rh_pos = -1.0;
            s.rh_tx_time = 110;
        }
        let sends_before = srv
            .state
            .lock()
            .await
            .seen_paths
            .iter()
            .filter(|p| p.starts_with("POST /api/v1/sendTx"))
            .count();
        let err = verify_rh_hedge_fill(
            &api,
            &cfg,
            &mut rh_budget,
            &mut engine,
            &mut journal,
            aleph_tx::strategy::arcus_rh_turnover::HedgeDispatch {
                hedge_id: 99,
                side: OrderSide::Buy,
                qty: 1.0,
                limit_price: 100.06,
                retry_attempt: 0,
                ref_maker_px: 100.01,
            },
            1.0,
            100.06,
            "rh-opp-new".to_owned(),
            &mut prev_pos,
            &mut prev_tx,
            &mut unverified_zero,
            &mut recheck_at,
            &opts,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("late fill"), "{err}");
        assert!(engine.is_halted());
        let sends_after = srv
            .state
            .lock()
            .await
            .seen_paths
            .iter()
            .filter(|p| p.starts_with("POST /api/v1/sendTx"))
            .count();
        assert_eq!(
            sends_after, sends_before,
            "opposite-side hedge must not transmit when pre-send check catches late fill"
        );

        // Part B: If pre-send check sees unchanged position (`0.0 == 0.0`) but delayed `tx_time`
        // advance (`100 -> 115`), `prev_tx` MUST advance to `Some(115)` before sending the retry.
        let srv_b = spawn_fake_venue(FakeVenueState {
            rh_tx_time: 115,
            rh_fill_qty_on_send: 1.0,
            advance_rh_tx_on_send: false, // Force post-send tx_time to NOT advance unless precheck advances first!
            ..Default::default()
        })
        .await;
        let api_b = HttpFakeVenueApi::new(srv_b.base_url.clone());
        let mut engine_b = ArcusRhTurnoverEngine::new(cfg.clone()).unwrap();
        let mut prev_pos_b = 0.0;
        let mut prev_tx_b = Some(100);
        let mut unverified_b = true;
        let mut recheck_b = Some(1_000);
        // Should halt cleanly on stale post-send watermark (instead of falsely reading `115 > 100`!).
        let err_b = verify_rh_hedge_fill(
            &api_b,
            &cfg,
            &mut rh_budget,
            &mut engine_b,
            &mut journal,
            aleph_tx::strategy::arcus_rh_turnover::HedgeDispatch {
                hedge_id: 2,
                side: OrderSide::Sell,
                qty: 1.0,
                limit_price: 99.95,
                retry_attempt: 1,
                ref_maker_px: 100.01,
            },
            1.0,
            99.95,
            "rh-stale-precheck".to_owned(),
            &mut prev_pos_b,
            &mut prev_tx_b,
            &mut unverified_b,
            &mut recheck_b,
            &opts,
        )
        .await
        .unwrap_err();
        assert!(err_b.to_string().contains("transaction_time"), "{err_b}");
        assert_eq!(prev_tx_b, Some(115));
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn fills_backfill_defers_on_low_budget_and_halts_on_oversized_window() {
        use futures::{SinkExt, StreamExt};
        use tokio::net::TcpListener;
        use tokio_tungstenite::{accept_async, tungstenite::Message};

        // Part A: an underfunded IP bucket defers the backfill. A terminal order keeps its
        // reservation, makes no partial `/v1/fills` read, and fails closed once the deferral
        // outlasts `MAX_FILLS_BUDGET_WAIT_MS`.
        let dir = test_dir("fills_defer_halt");
        let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
        let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
        let mut oms = ArcusMakerOms::new();
        let cid = "a-0001-000000000001";
        oms.on_place_submit(
            1,
            OrderSide::Buy,
            cid.to_owned(),
            cid.to_owned(),
            100.0,
            1.0,
            1_000,
        );
        oms.on_place_receipt(1, 200, Some("oid-td".to_owned()), "OPEN");
        oms.request_cancel(1, 1_100);
        let srv_a = spawn_fake_venue(FakeVenueState::default()).await;
        let api_a = HttpFakeVenueApi::new(srv_a.base_url.clone());
        // A round costs openOrders + `/v1/order` + a full backfill. Leave the bucket short of
        // that by more than the 30 s budget wait refills at 1 token/s, so it never recovers.
        let round_weight =
            ARCUS_IP_WEIGHT_OPEN_ORDERS_BASE + ARCUS_IP_WEIGHT_ORDER + FILLS_BACKFILL_MAX_WEIGHT;
        let mut ip_bucket = IpReadBucketGuard::new(1_500, 1, 10_000, 5).unwrap();
        let shortfall = u32::try_from(MAX_FILLS_BUDGET_WAIT_MS / 1_000).unwrap() + 10;
        assert!(
            ip_bucket
                .try_acquire(5_000, 1_500 - (round_weight - shortfall))
                .is_allowed()
        );
        let mut seen = HashSet::new();
        let mut last_fill_ts_us = 1_700_000_000_000_000_u64;
        let mut last_poll_ms = 0_u64;
        reconcile_pending_maker_orders(
            &api_a,
            &mut ip_bucket,
            &mut engine,
            &mut oms,
            &mut journal,
            &mut seen,
            &mut last_fill_ts_us,
            &mut last_poll_ms,
            false,
            5_000,
            2_000_000,
        )
        .await
        .unwrap();
        assert!(
            oms.get(1).is_some(),
            "a deferred backfill must keep the reservation"
        );
        assert_eq!(oms.get(1).unwrap().budget_deferred_since_ms, Some(5_000));
        assert!(
            srv_a.state.lock().await.seen_paths.is_empty(),
            "an unfunded round must not spend IP weight on lookups or a partial read"
        );
        let Err(err) = reconcile_pending_maker_orders(
            &api_a,
            &mut ip_bucket,
            &mut engine,
            &mut oms,
            &mut journal,
            &mut seen,
            &mut last_fill_ts_us,
            &mut last_poll_ms,
            false,
            5_000 + MAX_FILLS_BUDGET_WAIT_MS + 1,
            2_000_000,
        )
        .await
        else {
            panic!("a release deferred past the budget wait must fail closed");
        };
        assert!(err.to_string().contains("without IP budget"), "err={err}");
        assert!(engine.is_halted());
        assert!(oms.get(1).is_some());

        // Part B: in the live loop, a reconnect backfill window of 2,005 fills exceeds
        // `FILLS_MAX_PAGES` pages. No retry can complete it, so the canary halts on the first
        // pass instead of re-reading 20 pages every tick.
        let shm_path = dir.join("bbo.shm");
        let now_ns = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        )
        .unwrap();
        let now_us = now_ns / 1_000;
        write_test_shm_file(
            &shm_path,
            1005,
            7,
            8,
            Some((99.98, 100.02, 5.0, 5.0, now_ns)),
            Some((99.99, 100.01, 5.0, 5.0, now_ns)),
        );
        let mut cfg = base_live_test_cfg(&dir, &shm_path);
        cfg.poll_interval_ms = 5;
        let fills: Vec<serde_json::Value> = (0..2_005_u64)
            .map(|i| {
                json!({
                    "tradeId": format!("tr-big-{i:04}"),
                    "orderId": "oid-m99",
                    "clientId": "c-m99",
                    "marketId": 99,
                    "side": "BUY",
                    "size": "0.01",
                    "price": "100.0",
                    "fee": "0",
                    "role": "MAKER",
                    "createdAt": now_us + 50_000 + i * 10,
                })
            })
            .collect();
        let srv_b = spawn_fake_venue(FakeVenueState {
            arcus_equity: 250.0,
            rh_equity: 250.0,
            rh_tx_time: 100,
            arcus_fills: fills,
            ..Default::default()
        })
        .await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_url = format!("ws://{}", listener.local_addr().unwrap());
        let ws_task = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let mut ws = accept_async(stream).await.unwrap();
            let _ = ws
                .send(Message::Text(
                    json!({ "type": "connected", "connection_id": "conn-tr" })
                        .to_string()
                        .into(),
                ))
                .await;
            for _ in 0..4 {
                if let Some(Ok(Message::Text(txt))) = ws.next().await {
                    let v: serde_json::Value = serde_json::from_str(&txt).unwrap_or_default();
                    let ch = v["channel"].as_str().unwrap_or("");
                    let ack = match ch {
                        "orders" => json!({
                            "type": "subscribed", "channel": "orders",
                            "contents": { "isSnapshot": true, "lastSequenceId": 100, "openOrders": [], "recentClosedOrders": [] }
                        }),
                        "userFills" => json!({
                            "type": "subscribed", "channel": "userFills",
                            "contents": { "isSnapshot": true, "fills": [] }
                        }),
                        "positions" => json!({
                            "type": "subscribed", "channel": "positions",
                            "contents": {
                                "isSnapshot": true,
                                "lastSequenceId": 100,
                                "positions": {
                                    "1": { "marketId": 1, "marketDisplayName": "NVDA-USD", "side": "LONG", "size": "1.0" }
                                }
                            }
                        }),
                        _ => json!({
                            "type": "subscribed", "channel": "account",
                            "contents": {
                                "isSnapshot": true, "accountIndex": 0, "accountEquity": "250.0",
                                "freeCollateral": "250.0", "netQuoteBalance": "250.0", "lastSequenceId": 100
                            }
                        }),
                    };
                    let _ = ws.send(Message::Text(ack.to_string().into())).await;
                }
            }
            tokio::time::sleep(Duration::from_millis(2_000)).await;
        });
        let api_b = HttpFakeVenueApi::new(srv_b.base_url.clone());
        let j2 = dir.join("j_loop.ndjson");
        let mut cfg2 = cfg.clone();
        cfg2.journal_path = j2;
        let err = run_canary_live_with_api(
            &cfg2,
            true,
            &api_b,
            std::future::pending::<&'static str>(),
            CanaryLoopOptions {
                max_ticks: Some(8),
                private_ws_enabled: true,
                private_ws_url_override: Some(ws_url),
                ..Default::default()
            },
        )
        .await
        .expect_err("an oversized fills window must halt the canary");
        ws_task.abort();
        assert!(err.to_string().contains("exceeds"), "err={err}");
        let st_b = srv_b.state.lock().await;
        let fills_reqs = st_b
            .seen_paths
            .iter()
            .filter(|p| p.starts_with("GET /v1/fills"))
            .count();
        // One full pass of `FILLS_MAX_PAGES` pages, no per-tick retries.
        assert_eq!(
            fills_reqs, FILLS_MAX_PAGES as usize,
            "fills_reqs={fills_reqs}"
        );
        drop(st_b);
        assert!(ExecutionJournal::check_clean_restart(&cfg2.journal_path).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pending_create_order_id_backfilled_from_open_orders_and_partial_fill_journal_sum() {
        let dir = test_dir("oid_backfill_partial");
        let jpath = dir.join("journal.ndjson");
        let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
        let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
        let mut oms = ArcusMakerOms::new();

        // Part A: PendingCreate (order_id=None) -> seen in `/v1/openOrders` -> order_id backfilled ->
        // next round absent from openOrders, `/v1/order/{id}` confirms CANCELED and releases cleanly!
        let cid1 = "a-0001-000000000001";
        oms.on_place_submit(
            1,
            OrderSide::Buy,
            cid1.to_owned(),
            cid1.to_owned(),
            100.0,
            1.0,
            1_000,
        );
        oms.request_cancel(1, 1_100);
        let srv = spawn_fake_venue(FakeVenueState {
            arcus_open_orders: vec![json!({
                "orderId": "oid-from-open",
                "clientId": cid1,
                "marketId": 1,
                "side": "BUY",
                "status": "OPEN",
                "price": "100.0",
                "originalSize": "1.0",
                "remainingSize": "1.0",
                "updatedAt": 1
            })],
            next_cancel_responses: vec![(400, json!({ "error": "ORDER_NOT_FOUND" }))].into(),
            ..Default::default()
        })
        .await;
        let api = HttpFakeVenueApi::new(srv.base_url.clone());
        let mut ip_bucket = IpReadBucketGuard::default();
        let mut seen = HashSet::new();
        let mut last_fill_ts_us = 1_700_000_000_000_000_u64;
        let mut last_poll_ms = 0_u64;
        reconcile_pending_maker_orders(
            &api,
            &mut ip_bucket,
            &mut engine,
            &mut oms,
            &mut journal,
            &mut seen,
            &mut last_fill_ts_us,
            &mut last_poll_ms,
            false,
            5_000,
            2_000_000,
        )
        .await
        .unwrap();
        assert_eq!(
            oms.get(1).and_then(|o| o.order_id.as_deref()),
            Some("oid-from-open")
        );

        // Now order disappears from openOrders and `/v1/order/oid-from-open` returns CANCELED.
        {
            let mut s = srv.state.lock().await;
            s.arcus_open_orders.clear();
            s.arcus_order_lookup.insert(
                "oid-from-open".to_owned(),
                vec![(
                    200,
                    json!({
                        "orderId": "oid-from-open", "clientId": cid1, "marketId": 1,
                        "side": "BUY", "status": "CANCELED", "price": "100.0",
                        "originalSize": "1.0", "remainingSize": "1.0", "updatedAt": 2
                    }),
                )],
            );
        }
        reconcile_pending_maker_orders(
            &api,
            &mut ip_bucket,
            &mut engine,
            &mut oms,
            &mut journal,
            &mut seen,
            &mut last_fill_ts_us,
            &mut last_poll_ms,
            false,
            6_000,
            2_000_000,
        )
        .await
        .unwrap();
        assert!(
            oms.get(1).is_none(),
            "backfilled order_id must enable CANCELED release"
        );

        // Part B: Two partial fills (0.4 + 0.6) record cumulative `filled_qty: 1.0` in journal.
        let cid2 = "a-0001-000000000002";
        oms.on_place_submit(
            2,
            OrderSide::Buy,
            cid2.to_owned(),
            cid2.to_owned(),
            100.0,
            1.0,
            2_000,
        );
        for (idx, q) in [(1, 0.4), (2, 0.6)] {
            let f = ArcusFillSnap {
                trade_id: format!("tr-p-{idx}"),
                order_id: "oid-p2".to_owned(),
                client_id: Some(cid2.to_owned()),
                market_id: 1,
                side: OrderSide::Buy,
                qty: q,
                price: 100.0,
                fee_usd: None,
                created_at_us: 1_700_000_000_100_000 + idx * 1_000,
            };
            apply_arcus_fill(1, &f, &mut engine, &mut oms, &mut journal, &mut seen).unwrap();
        }
        let jraw = fs::read_to_string(&jpath).unwrap();
        let last_line = jraw.lines().last().unwrap();
        let val: serde_json::Value = serde_json::from_str(last_line).unwrap();
        assert_eq!(val["event"], "intent_terminal");
        assert_eq!(val["status"], "filled");
        let filled: f64 = val["filled_qty"].as_str().unwrap().parse().unwrap();
        assert!(
            (filled - 1.0).abs() < 1e-9,
            "expected cumulative filled_qty=1.0, got: {last_line}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn fills_cursor_stalled_on_one_microsecond_halts_instead_of_completing() {
        let dir = test_dir("exact_cursor_stall");
        let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
        let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
        let mut oms = ArcusMakerOms::new();
        let base_ts = 1_700_000_000_000_000_u64;
        // All 1,005 fills share the window's `from` microsecond. Page 0 is full and its oldest
        // fill sits exactly at `from`, so it is not proof of the window's end; page 1 cannot
        // move the cursor. Reporting `Complete` would drop 5 fills, and no retry can page past
        // them, so the poll must fail closed.
        let exact_from_us = base_ts - 1_000_000;
        let fills: Vec<serde_json::Value> = (0..1_005_u64)
            .map(|i| {
                json!({
                    "tradeId": format!("tr-eq-{i:04}"), "orderId": "oid-eq", "clientId": "c-eq",
                    "marketId": 99, "side": "BUY", "size": "0.01", "price": "100.0",
                    "fee": "0", "role": "MAKER", "createdAt": exact_from_us,
                })
            })
            .collect();
        let srv = spawn_fake_venue(FakeVenueState {
            arcus_fills: fills,
            ..Default::default()
        })
        .await;
        let api = HttpFakeVenueApi::new(srv.base_url.clone());
        let mut ip_bucket = IpReadBucketGuard::default();
        let mut seen = HashSet::new();
        let mut last_fill_ts_us = base_ts;
        let mut last_poll_ms = 0_u64;
        let err = poll_arcus_fills_paginated(
            &api,
            &mut ip_bucket,
            &mut engine,
            &mut oms,
            &mut journal,
            &mut seen,
            &mut last_fill_ts_us,
            &mut last_poll_ms,
            1_000,
            true,
            0,
            None,
        )
        .await
        .expect_err("a stalled fills cursor must fail closed");
        assert!(
            err.to_string().contains("cursor cannot advance"),
            "err={err}"
        );
        assert!(engine.is_halted());
        assert_eq!(
            last_fill_ts_us, base_ts,
            "a failed poll must not move the watermark"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn fills_pagination_exclusive_to_retrieves_boundary_fills_via_min_ts_plus_one() {
        let dir = test_dir("exclusive_to");
        let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
        let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
        let mut oms = ArcusMakerOms::new();
        let mut ip_bucket = IpReadBucketGuard::default();
        let mut seen = HashSet::new();

        let base_ts = 1_700_000_000_000_000_u64;
        let boundary_ts = base_ts + 50_000;
        let mut fills = Vec::new();
        // 15 older fills strictly below boundary_ts (market 99 so MAX_PENDING_HEDGES is not hit)
        for i in 0..15_u64 {
            fills.push(json!({
                "tradeId": format!("tr-old-{i:02}"), "orderId": "oid-old", "clientId": "c-old",
                "marketId": 99, "side": "BUY", "size": "0.01", "price": "100.0",
                "fee": "0", "role": "MAKER", "createdAt": base_ts + 1_000 + i * 1_000,
            }));
        }
        // 12 fills sharing exact `boundary_ts` (split across page 0 limit=1000 and page 1):
        // under exclusive `to` (`ts < to`), `to = min_ts` would drop the spilled boundary fills,
        // while `to = min_ts + 1` retrieves every single one.
        for i in 0..12_u64 {
            fills.push(json!({
                "tradeId": format!("tr-bnd-{i:02}"), "orderId": "oid-bnd",
                "clientId": format!("c-bnd-{i:02}"),
                "marketId": 1, "side": "BUY", "size": "0.01", "price": "100.0",
                "fee": "0", "role": "MAKER", "createdAt": boundary_ts,
            }));
        }
        // 995 newer fills above boundary_ts (12 on market 1, 983 on market 99): page 0 holds
        // those plus 5 of the 12 boundary fills, so the boundary group spills onto page 1.
        for i in 0..995_u64 {
            let market_id = if i < 12 { 1 } else { 99 };
            fills.push(json!({
                "tradeId": format!("tr-new-{i:03}"), "orderId": "oid-new", "clientId": "c-new",
                "marketId": market_id, "side": "BUY", "size": "0.01", "price": "100.0",
                "fee": "0", "role": "MAKER", "createdAt": boundary_ts + 1_000 + i * 1_000,
            }));
        }

        let srv = spawn_fake_venue(FakeVenueState {
            arcus_fills: fills,
            exclusive_fills_to: true,
            ..Default::default()
        })
        .await;
        let api = HttpFakeVenueApi::new(srv.base_url.clone());
        let mut last_fill_ts_us = base_ts;
        let mut last_poll_ms = 0_u64;
        let out = poll_arcus_fills_paginated(
            &api,
            &mut ip_bucket,
            &mut engine,
            &mut oms,
            &mut journal,
            &mut seen,
            &mut last_fill_ts_us,
            &mut last_poll_ms,
            1_000,
            true,
            0,
            None,
        )
        .await
        .unwrap();
        assert_eq!(out, FillsPollOutcome::Complete);
        // All 12 boundary fills + 12 newer market-1 fills = 24 unique market-1 fills applied.
        assert_eq!(
            seen.len(),
            24,
            "must not drop fills at min_ts under exclusive `to`"
        );
        assert_eq!(engine.metrics().passive_fills, 24);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ws_canceled_with_unapplied_partial_fill_keeps_reservation_until_fill_applies() {
        use aleph_tx::exchanges::arcus::private_ws::ArcusWsOrder;

        let dir = test_dir("ws_cancel_partial");
        let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
        let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
        let mut oms = ArcusMakerOms::new();
        let mut budget =
            ArcusThreePoolBudget::new(0, 0.0, ArcusColdStartPacerConfig::default()).unwrap();
        let cid = "a-0001-000000000001";
        oms.on_place_submit(
            1,
            OrderSide::Buy,
            cid.to_owned(),
            cid.to_owned(),
            100.0,
            1.0,
            1_000,
        );
        oms.on_place_receipt(1, 200, Some("oid-cp".to_owned()), "OPEN");
        oms.request_cancel(1, 1_100);
        let srv = spawn_fake_venue(FakeVenueState::default()).await;
        let api = HttpFakeVenueApi::new(srv.base_url.clone());

        // Arcus: a cancel after partial fills arrives as CANCELED with
        // `remainingSize = originalSize - filled`. The 0.4 fill has not reached the engine.
        let canceled: ArcusWsOrder = serde_json::from_value(json!({
            "orderId": "oid-cp", "clientId": cid, "marketId": 1, "side": "BUY",
            "status": "CANCELED", "price": "100.0",
            "originalSize": "1.0", "remainingSize": "0.6",
        }))
        .unwrap();
        apply_ws_order_update(
            &api,
            &mut budget,
            &mut engine,
            &mut oms,
            &mut journal,
            &canceled,
            2_000,
            false,
        )
        .await
        .unwrap();
        let ord = oms
            .get(1)
            .expect("CANCELED with an unapplied fill must stay reserved");
        assert!((ord.unapplied_venue_fill_qty() - 0.4).abs() < 1e-12);
        assert_eq!(oms.due_reconcile_seqs(2_300, true), vec![1]);

        // The fill arrives: it is applied, hedged, and releases the order.
        let mut seen = HashSet::new();
        apply_arcus_fill(
            1,
            &ArcusFillSnap {
                trade_id: "tr-cp".to_owned(),
                order_id: "oid-cp".to_owned(),
                client_id: Some(cid.to_owned()),
                market_id: 1,
                side: OrderSide::Buy,
                qty: 0.4,
                price: 100.0,
                fee_usd: None,
                created_at_us: 1_700_000_000_000_000,
            },
            &mut engine,
            &mut oms,
            &mut journal,
            &mut seen,
        )
        .unwrap();
        assert!(
            oms.is_empty(),
            "the reported fill releases the canceled order"
        );
        assert!((engine.metrics().arc_confirmed_pos - 0.4).abs() < 1e-9);
        assert_eq!(engine.metrics().pending_hedge_count, 1);
        let journal_text = fs::read_to_string(dir.join("j.ndjson")).unwrap();
        let last: serde_json::Value =
            serde_json::from_str(journal_text.lines().last().unwrap()).unwrap();
        assert_eq!(last["event"], "intent_terminal");
        assert_eq!(last["status"], "canceled");
        let filled: f64 = last["filled_qty"].as_str().unwrap().parse().unwrap();
        assert!((filled - 0.4).abs() < 1e-12);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cancel_lease_recovery_waits_for_ip_budget_then_backfills_completely() {
        let dir = test_dir("cl_fills_wait");
        let shm_path = dir.join("bbo.shm");
        let now_ns = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        )
        .unwrap();
        write_test_shm_file(
            &shm_path,
            1005,
            7,
            8,
            Some((99.98, 100.02, 5.0, 5.0, now_ns)),
            Some((99.99, 100.01, 5.0, 5.0, now_ns)),
        );
        let cfg = base_live_test_cfg(&dir, &shm_path);
        let srv = spawn_fake_venue(FakeVenueState {
            arcus_equity: 250.0,
            rh_equity: 250.0,
            rh_tx_time: 120,
            ..Default::default()
        })
        .await;
        let api = HttpFakeVenueApi::new(srv.base_url.clone());
        let mut journal = ExecutionJournal::open_and_check_restart(&cfg.journal_path).unwrap();
        let mut rh_budget = LighterStandardBudget::default();
        let mut engine = ArcusRhTurnoverEngine::new(cfg.clone()).unwrap();
        let mut oms = ArcusMakerOms::new();
        let mut daily_loss =
            DailyLossGuard::open(None, cfg.daily_loss_limit_pct, 500.0, utc_day_now()).unwrap();
        let mut seen = HashSet::new();
        let mut last_fill_us = 0;
        let mut last_poll_ms = 0;
        let mut prev_tx = Some(100);
        let mut obs_eq = 500.0;
        let mut pnl_ref = 0.0;

        // Part A: the bucket is 25 tokens (1 s of refill) short of funding the worst-case
        // openOrders read plus a full backfill. Recovery waits about a second, then reads
        // fills once, completely.
        let mut ip_bucket = IpReadBucketGuard::default();
        let start_ms = unix_ms().unwrap();
        let drain =
            ip_bucket.capacity() - FILLS_BACKFILL_MAX_WEIGHT - ARCUS_IP_WEIGHT_OPEN_ORDERS_MAX
                + ARCUS_IP_WEIGHT_OPEN_ORDERS_BASE
                + 25;
        assert!(ip_bucket.try_acquire(start_ms, drain).is_allowed());
        let started = Instant::now();
        let lease = recover_cancel_lease(
            &api,
            &cfg,
            &mut ip_bucket,
            &mut rh_budget,
            &mut engine,
            &mut oms,
            &mut journal,
            &mut daily_loss,
            &mut seen,
            &mut last_fill_us,
            &mut last_poll_ms,
            &mut prev_tx,
            &mut obs_eq,
            &mut pnl_ref,
        )
        .await
        .expect("recovery completes once the bucket can fund a full backfill");
        assert!(lease.allows_new_exposure(Instant::now()));
        assert!(
            started.elapsed() >= Duration::from_millis(900),
            "must wait for budget"
        );
        let fills_calls = srv
            .state
            .lock()
            .await
            .seen_paths
            .iter()
            .filter(|p| p.starts_with("GET /v1/fills"))
            .count();
        assert_eq!(fills_calls, 1, "one complete read, no partial attempts");

        // Part B: a bucket that cannot recover within `MAX_FILLS_BUDGET_WAIT_MS` fails closed
        // immediately instead of sleeping.
        let mut slow_bucket = IpReadBucketGuard::new(1_500, 1, 10_000, 5).unwrap();
        assert!(
            slow_bucket
                .try_acquire(unix_ms().unwrap(), 1_480)
                .is_allowed()
        );
        let mut engine_b = ArcusRhTurnoverEngine::new(cfg.clone()).unwrap();
        let started_b = Instant::now();
        let Err(err) = recover_cancel_lease(
            &api,
            &cfg,
            &mut slow_bucket,
            &mut rh_budget,
            &mut engine_b,
            &mut oms,
            &mut journal,
            &mut daily_loss,
            &mut seen,
            &mut last_fill_us,
            &mut last_poll_ms,
            &mut prev_tx,
            &mut obs_eq,
            &mut pnl_ref,
        )
        .await
        else {
            panic!("an unrecoverable IP budget must fail CancelLease recovery closed");
        };
        assert!(
            err.to_string().contains("to fund a fills backfill"),
            "err={err}"
        );
        assert!(engine_b.is_halted());
        assert!(
            started_b.elapsed() < Duration::from_millis(500),
            "must not sleep first"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    fn open_pending_cancel_oms(cid: &str, oid: &str, created_ms: u64) -> ArcusMakerOms {
        let mut oms = ArcusMakerOms::new();
        oms.on_place_submit(
            1,
            OrderSide::Buy,
            cid.to_owned(),
            cid.to_owned(),
            100.0,
            1.0,
            created_ms,
        );
        oms.on_place_receipt(1, 200, Some(oid.to_owned()), "OPEN");
        oms.request_cancel(1, created_ms + 100);
        oms
    }

    #[tokio::test]
    async fn pending_cancel_404_and_absence_waits_for_history_row_then_halts() {
        let dir = test_dir("pc_404_history");
        let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
        let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
        let cid = "a-0001-000000000001";
        let mut oms = open_pending_cancel_oms(cid, "oid-h", 1_000);
        // Absent from openOrders, `/v1/order/oid-h` 404, no history row.
        let srv = spawn_fake_venue(FakeVenueState::default()).await;
        let api = HttpFakeVenueApi::new(srv.base_url.clone());
        let mut ip_bucket = IpReadBucketGuard::default();
        let mut seen = HashSet::new();
        let mut last_fill_ts_us = 1_700_000_000_000_000_u64;
        let mut last_poll_ms = 0_u64;
        let mut now_ms = 10_000_u64;
        macro_rules! round {
            ($now:expr, $oms:expr) => {
                reconcile_pending_maker_orders(
                    &api,
                    &mut ip_bucket,
                    &mut engine,
                    $oms,
                    &mut journal,
                    &mut seen,
                    &mut last_fill_ts_us,
                    &mut last_poll_ms,
                    false,
                    $now,
                    2_000_000,
                )
                .await
            };
        }
        round!(now_ms, &mut oms).unwrap();
        let ord = oms.get(1).expect("404 + absence must keep the reservation");
        assert_eq!(ord.state, MakerOrderState::PendingCancel);
        assert_eq!(ord.unresolved_evidence_rounds, 1);
        {
            let st = srv.state.lock().await;
            assert!(
                st.seen_paths
                    .iter()
                    .any(|p| p.starts_with("GET /v1/orders"))
            );
            assert!(
                !st.seen_paths.iter().any(|p| p.starts_with("GET /v1/fills")),
                "no terminal evidence, so no release backfill"
            );
        }

        // Part A: a terminal history row is the evidence; the order releases after a backfill.
        srv.state.lock().await.arcus_order_history = vec![json!({
            "orderId": "oid-h", "clientId": cid, "marketId": 1, "side": "BUY",
            "status": "CANCELED", "price": "100.0", "originalSize": "1.0",
            "remainingSize": "1.0", "updatedAt": 1_700_000_000_000_000_u64,
        })];
        now_ms += 61_000;
        round!(now_ms, &mut oms).unwrap();
        assert!(oms.is_empty(), "terminal history row releases the order");
        assert!(!engine.is_halted());

        // Part B: without any history row the canary fails closed after N rounds.
        let mut oms = open_pending_cancel_oms(cid, "oid-h2", 1_000);
        srv.state.lock().await.arcus_order_history.clear();
        let mut halted = None;
        for _ in 0..=MAX_UNRESOLVED_EVIDENCE_ROUNDS {
            now_ms += 61_000;
            if let Err(err) = round!(now_ms, &mut oms) {
                halted = Some(err);
                break;
            }
            assert!(oms.get(1).is_some());
        }
        let err = halted.expect("no evidence must halt");
        assert!(
            err.to_string().contains("without authoritative evidence"),
            "{err}"
        );
        assert!(engine.is_halted());
        assert!(oms.get(1).is_some(), "the halt keeps the reservation");
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn reconcile_round_reserves_worst_case_list_charges_at_the_threshold() {
        // 1 order: openOrders 20 + floor(1000/50) + order 2 + orders 20 + floor(1000/20)
        // + two full fills pages 2 * (20 + floor(1000/20)) = 40 + 2 + 70 + 140.
        assert_eq!(reconcile_round_weight(1), 252);
        let dir = test_dir("round_threshold");
        let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
        let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
        let mut oms = open_pending_cancel_oms("a-0001-000000000001", "oid-t", 1_000);
        let srv = spawn_fake_venue(FakeVenueState::default()).await;
        let api = HttpFakeVenueApi::new(srv.base_url.clone());
        let mut seen = HashSet::new();
        let mut last_fill_ts_us = 1_700_000_000_000_000_u64;
        let mut last_poll_ms = 0_u64;
        // One token short: the round must not start, and the deferral clock starts.
        let mut short = drained_ip_bucket(reconcile_round_weight(1) - 1, 5_000);
        reconcile_pending_maker_orders(
            &api,
            &mut short,
            &mut engine,
            &mut oms,
            &mut journal,
            &mut seen,
            &mut last_fill_ts_us,
            &mut last_poll_ms,
            false,
            5_000,
            2_000_000,
        )
        .await
        .unwrap();
        assert!(srv.state.lock().await.seen_paths.is_empty());
        assert_eq!(oms.get(1).unwrap().budget_deferred_since_ms, Some(5_000));
        // Exactly funded: the round runs and the clock clears only after it completed.
        let mut exact = drained_ip_bucket(reconcile_round_weight(1), 6_000);
        reconcile_pending_maker_orders(
            &api,
            &mut exact,
            &mut engine,
            &mut oms,
            &mut journal,
            &mut seen,
            &mut last_fill_ts_us,
            &mut last_poll_ms,
            false,
            6_000,
            2_000_000,
        )
        .await
        .unwrap();
        assert!(!srv.state.lock().await.seen_paths.is_empty());
        assert_eq!(oms.get(1).unwrap().budget_deferred_since_ms, None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn terminal_evidence_widens_the_same_rounds_backfill_window() {
        let dir = test_dir("evidence_window");
        let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
        let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
        let cid = "a-0001-000000000001";
        let created_ms = 1_700_000_000_000_u64;
        let mut oms = open_pending_cancel_oms(cid, "oid-w", created_ms);
        let mut init = FakeVenueState::default();
        init.arcus_order_lookup.insert(
            "oid-w".to_owned(),
            vec![(
                200,
                json!({
                    "orderId": "oid-w", "clientId": cid, "marketId": 1, "side": "BUY",
                    "status": "FILLED", "price": "100.0", "originalSize": "1.0",
                    "remainingSize": "0", "updatedAt": 1,
                }),
            )],
        );
        // The fill is 100 s older than the watermark: only a window widened to the order's
        // creation time finds it.
        init.arcus_fills.push(json!({
            "tradeId": "tr-old", "orderId": "oid-w", "clientId": cid, "marketId": 1,
            "side": "BUY", "size": "1.0", "price": "100.0", "fee": "0", "role": "MAKER",
            "createdAt": created_ms * 1_000 + 500_000,
        }));
        let srv = spawn_fake_venue(init).await;
        let api = HttpFakeVenueApi::new(srv.base_url.clone());
        let mut ip_bucket = IpReadBucketGuard::default();
        let mut seen = HashSet::new();
        let mut last_fill_ts_us = (created_ms + 100_000) * 1_000;
        let mut last_poll_ms = 0_u64;
        reconcile_pending_maker_orders(
            &api,
            &mut ip_bucket,
            &mut engine,
            &mut oms,
            &mut journal,
            &mut seen,
            &mut last_fill_ts_us,
            &mut last_poll_ms,
            false,
            created_ms + 5_000,
            2_000_000,
        )
        .await
        .unwrap();
        assert!(oms.is_empty(), "released in the first round");
        assert_eq!(engine.metrics().passive_fills, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unparsable_fill_fails_closed_and_dedup_keys_on_order_and_trade() {
        let dir = test_dir("fill_parse_dedup");
        let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
        let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
        let mut oms = ArcusMakerOms::new();
        let mut seen = HashSet::new();
        let mut fill = ArcusFillSnap {
            trade_id: "tr-1".to_owned(),
            order_id: "oid-a".to_owned(),
            client_id: None,
            market_id: 1,
            side: OrderSide::Buy,
            qty: f64::NAN,
            price: 100.0,
            fee_usd: None,
            created_at_us: 1_700_000_000_000_000,
        };
        let err = apply_arcus_fill(1, &fill, &mut engine, &mut oms, &mut journal, &mut seen)
            .expect_err("an unparsable fill must fail closed");
        assert!(err.to_string().contains("unusable size/price"), "{err}");
        assert!(engine.is_halted());
        assert!(seen.is_empty(), "never marked seen without being applied");

        let mut engine = ArcusRhTurnoverEngine::new(ArcusRhTurnoverConfig::default()).unwrap();
        fill.qty = 0.1;
        apply_arcus_fill(1, &fill, &mut engine, &mut oms, &mut journal, &mut seen).unwrap();
        apply_arcus_fill(1, &fill, &mut engine, &mut oms, &mut journal, &mut seen).unwrap();
        let other_side = ArcusFillSnap {
            order_id: "oid-b".to_owned(),
            ..fill.clone()
        };
        apply_arcus_fill(
            1,
            &other_side,
            &mut engine,
            &mut oms,
            &mut journal,
            &mut seen,
        )
        .unwrap();
        assert_eq!(
            engine.metrics().passive_fills,
            2,
            "duplicate dropped, other order kept"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lot_size_must_be_a_multiple_of_both_venue_steps() {
        let rh = rh_size_step(2).unwrap();
        assert_eq!(rh, Decimal::new(1, 2));
        validate_lot_size_steps(0.01, Decimal::new(1, 3), rh).unwrap();
        validate_lot_size_steps(0.05, Decimal::new(1, 2), rh).unwrap();
        assert!(validate_lot_size_steps(0.015, Decimal::new(1, 3), rh).is_err());
        assert!(validate_lot_size_steps(0.01, Decimal::new(1, 1), rh).is_err());
        assert!(rh_size_step(13).is_err());
    }

    #[tokio::test]
    async fn cancel_lease_recovery_polls_async_cancels_and_halts_on_unhedged_net() {
        let dir = test_dir("cl_async_net");
        let shm_path = dir.join("bbo.shm");
        let cfg = base_live_test_cfg(&dir, &shm_path);
        let mut journal = ExecutionJournal::open_and_check_restart(&cfg.journal_path).unwrap();
        let mut rh_budget = LighterStandardBudget::default();
        let mut daily_loss =
            DailyLossGuard::open(None, cfg.daily_loss_limit_pct, 500.0, utc_day_now()).unwrap();
        let mut seen = HashSet::new();
        let (mut last_fill_us, mut last_poll_ms, mut prev_tx) = (0, 0, Some(100));
        let (mut obs_eq, mut pnl_ref) = (500.0, 0.0);
        let resting = json!({
            "orderId": "slow-1", "clientId": "a-0001-000000000001", "marketId": 1,
            "side": "BUY", "status": "OPEN", "price": "99.98", "originalSize": "1.0",
            "remainingSize": "1.0", "updatedAt": 1,
        });

        // Part A: the first openOrders read still lists the canceled order; the second is
        // empty. Recovery must poll instead of failing on the first read.
        let srv = spawn_fake_venue(FakeVenueState {
            arcus_equity: 250.0,
            rh_equity: 250.0,
            rh_tx_time: 120,
            arcus_open_orders: vec![resting.clone()],
            clear_open_orders_after_reads: Some(1),
            ..Default::default()
        })
        .await;
        let api = HttpFakeVenueApi::new(srv.base_url.clone());
        let mut engine = ArcusRhTurnoverEngine::new(cfg.clone()).unwrap();
        let mut oms = ArcusMakerOms::new();
        let mut ip_bucket = IpReadBucketGuard::default();
        let lease = recover_cancel_lease(
            &api,
            &cfg,
            &mut ip_bucket,
            &mut rh_budget,
            &mut engine,
            &mut oms,
            &mut journal,
            &mut daily_loss,
            &mut seen,
            &mut last_fill_us,
            &mut last_poll_ms,
            &mut prev_tx,
            &mut obs_eq,
            &mut pnl_ref,
        )
        .await
        .expect("asynchronous cancel completes on the second read");
        assert!(lease.allows_new_exposure(Instant::now()));
        assert_eq!(srv.state.lock().await.open_orders_reads, 2);

        // Part B: the venue shows an Arcus position the engine has no hedge for. Adopting it
        // would leave it unhedged, so recovery halts.
        let srv_b = spawn_fake_venue(FakeVenueState {
            arcus_equity: 250.0,
            rh_equity: 250.0,
            rh_tx_time: 130,
            arcus_pos: 0.5,
            rh_pos: 0.0,
            ..Default::default()
        })
        .await;
        let api_b = HttpFakeVenueApi::new(srv_b.base_url.clone());
        let mut engine_b = ArcusRhTurnoverEngine::new(cfg.clone()).unwrap();
        let mut ip_bucket_b = IpReadBucketGuard::default();
        let Err(err) = recover_cancel_lease(
            &api_b,
            &cfg,
            &mut ip_bucket_b,
            &mut rh_budget,
            &mut engine_b,
            &mut oms,
            &mut journal,
            &mut daily_loss,
            &mut seen,
            &mut last_fill_us,
            &mut last_poll_ms,
            &mut prev_tx,
            &mut obs_eq,
            &mut pnl_ref,
        )
        .await
        else {
            panic!("an unhedged venue net position must halt CancelLease recovery");
        };
        assert!(err.to_string().contains("unhedged"), "err={err}");
        assert!(engine_b.is_halted());
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn mandatory_fills_backfill_recalculates_real_fill_cost_breaker() {
        let dir = test_dir("reconciled_cost_breaker");
        let shm_path = dir.join("bbo_shm");
        let mut cfg = base_live_test_cfg(&dir, &shm_path);
        cfg.arcus_maker_fee_bps = 0.0; // Configured fee says 0 bp
        cfg.max_cost_per_million_usd = 5.0;
        cfg.min_cost_breaker_volume_usd = 100.0;

        let now_us = unix_ms().unwrap() * 1_000;
        let srv = spawn_fake_venue(FakeVenueState {
            arcus_equity: 250.0,
            rh_equity: 250.0,
            arcus_fills: vec![json!({
                "tradeId": "tr-cb-1",
                "orderId": "oid-cb-1",
                "clientId": "a-0001-000000000001",
                "marketId": 1,
                "side": "BUY",
                "size": "2.0",
                "price": "100.0",
                "fee": "0.05",
                "role": "MAKER",
                "createdAt": now_us,
            })],
            ..Default::default()
        })
        .await;
        let api = HttpFakeVenueApi::new(srv.base_url.clone());
        let mut ip_bucket = IpReadBucketGuard::default();
        let mut engine = ArcusRhTurnoverEngine::new_live(cfg).unwrap();
        let mut oms = ArcusMakerOms::new();
        let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
        let mut seen = HashSet::new();
        let mut last_fill_us = 0_u64;
        let mut last_poll_ms = 0_u64;

        mandatory_fills_backfill(
            &api,
            &mut ip_bucket,
            &mut engine,
            &mut oms,
            &mut journal,
            &mut seen,
            &mut last_fill_us,
            &mut last_poll_ms,
            "cost-breaker-test",
        )
        .await
        .unwrap();

        assert!((engine.arcus_fees_usd() - 0.05).abs() < 1e-9);
        let cost = engine
            .evaluate_reconciled_cost_breaker(
                unix_ms().unwrap(),
                engine.metrics().arcus_volume_usd,
                engine.arcus_fees_usd(),
            )
            .unwrap()
            .unwrap();
        assert!((cost - 250.0).abs() < 1e-6, "got {cost}");
        assert_eq!(
            engine.halt_reason(),
            Some(aleph_tx::strategy::arcus_rh_turnover::HaltReason::CostPerMillionBreached)
        );
        assert!(!engine.metrics().rh_fees_reconciled);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn nonblocking_60s_cost_breaker_defers_without_sleeping_on_low_budget_or_pending_hedge() {
        let dir = test_dir("nonblocking_cost_breaker");
        let shm_path = dir.join("bbo_shm");
        let mut cfg = base_live_test_cfg(&dir, &shm_path);
        cfg.arcus_maker_fee_bps = 0.0;
        cfg.max_cost_per_million_usd = 5.0;
        cfg.min_cost_breaker_volume_usd = 100.0;

        // The evaluation stamps the engine with the wall clock (`unix_ms()`), while this test
        // drives earlier steps at synthetic `now_ms + k`. Anchor 1 s in the past so the
        // synthetic steps always precede the wall clock and the engine's monotonic-clock guard
        // cannot trip on a fast runner.
        let now_ms = unix_ms().unwrap() - 1_000;
        let now_us = now_ms * 1_000;
        let srv = spawn_fake_venue(FakeVenueState {
            arcus_equity: 250.0,
            rh_equity: 250.0,
            arcus_fills: vec![json!({
                "tradeId": "tr-nb-1",
                "orderId": "oid-nb-1",
                "clientId": "a-0001-000000000001",
                "marketId": 1,
                "side": "BUY",
                "size": "2.0",
                "price": "100.0",
                "fee": "0.05",
                "role": "MAKER",
                "createdAt": now_us,
            })],
            ..Default::default()
        })
        .await;
        let api = HttpFakeVenueApi::new(srv.base_url.clone());
        let mut engine = ArcusRhTurnoverEngine::new_live(cfg).unwrap();
        let mut oms = ArcusMakerOms::new();
        let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("j.ndjson")).unwrap();
        let mut seen = HashSet::new();
        let mut last_fill_us = 0_u64;
        let mut last_poll_ms = 0_u64;
        let mut last_cb_ms = 0_u64;

        // (1) Low IP read budget -> defers immediately (< 100 ms, 0 sleep, 0 /v1/fills calls).
        let mut low_bucket = drained_ip_bucket(5, now_ms);
        let t0 = std::time::Instant::now();
        let ran_low = try_nonblocking_cost_breaker_eval(
            &api,
            &mut low_bucket,
            &mut engine,
            &mut oms,
            &mut journal,
            &mut seen,
            &mut last_fill_us,
            &mut last_poll_ms,
            &mut last_cb_ms,
            now_ms,
        )
        .await
        .unwrap();
        assert!(!ran_low);
        assert!(t0.elapsed() < Duration::from_millis(100));
        assert_eq!(last_cb_ms, 0);

        // (2) Pending RH hedge -> defers immediately without polling /v1/fills.
        let mut full_bucket = IpReadBucketGuard::default();
        engine
            .on_passive_fill_with_actual_fee(now_ms, OrderSide::Buy, None, 1.0, 100.0, Some(0.0))
            .unwrap();
        assert!(engine.pending_hedge_net_qty().abs() > 0.5);
        let ran_pending = try_nonblocking_cost_breaker_eval(
            &api,
            &mut full_bucket,
            &mut engine,
            &mut oms,
            &mut journal,
            &mut seen,
            &mut last_fill_us,
            &mut last_poll_ms,
            &mut last_cb_ms,
            now_ms + 1,
        )
        .await
        .unwrap();
        assert!(!ran_pending);
        assert_eq!(last_cb_ms, 0);

        // Clear hedge and verify funded non-blocking eval reconciles Arcus fills cleanly.
        let (arc_b, rh_b) = due_books(now_ms + 2);
        let step = engine.on_book(now_ms + 2, arc_b, rh_b).unwrap();
        let d = step.hedge_dispatch.unwrap();
        engine
            .on_hedge_complete(now_ms + 10, d.hedge_id, 1.0, 100.0, false)
            .unwrap();
        let ran_ok = try_nonblocking_cost_breaker_eval(
            &api,
            &mut full_bucket,
            &mut engine,
            &mut oms,
            &mut journal,
            &mut seen,
            &mut last_fill_us,
            &mut last_poll_ms,
            &mut last_cb_ms,
            now_ms + 20,
        )
        .await
        .unwrap();
        assert!(ran_ok);
        assert!(last_cb_ms > 0);
        assert!(!engine.metrics().rh_fees_reconciled);
        assert_eq!(
            engine.halt_reason(),
            Some(aleph_tx::strategy::arcus_rh_turnover::HaltReason::CostPerMillionBreached)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn live_startup_refuses_non_standard_or_unknown_rh_account_type() {
        for (label, account_type) in [("premium", json!(1)), ("missing", serde_json::Value::Null)] {
            let dir = test_dir(&format!("rh_account_type_{label}"));
            let shm_path = dir.join("bbo.shm");
            let now_ns = u64::try_from(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
            )
            .unwrap();
            write_test_shm_file(
                &shm_path,
                1005,
                7,
                8,
                Some((99.98, 100.02, 5.0, 5.0, now_ns)),
                Some((99.99, 100.01, 5.0, 5.0, now_ns)),
            );
            let cfg = base_live_test_cfg(&dir, &shm_path);
            let server = spawn_fake_venue(FakeVenueState {
                rh_account_type: Some(account_type),
                arcus_equity: 250.0,
                rh_equity: 250.0,
                rh_tx_time: 100,
                ..Default::default()
            })
            .await;
            let api = HttpFakeVenueApi::new(server.base_url.clone());
            let err = run_canary_live_with_api(
                &cfg,
                true,
                &api,
                std::future::pending::<&'static str>(),
                CanaryLoopOptions {
                    max_ticks: Some(5),
                    ..Default::default()
                },
            )
            .await
            .expect_err("non-Standard RH account must refuse live startup");
            assert!(
                err.to_string().contains("account_type"),
                "{label}: err={err}"
            );
            let _ = fs::remove_dir_all(&dir);
        }
        let cfg = ArcusRhTurnoverConfig::default();
        assert!(ensure_rh_standard_account(Some(0), &cfg).is_ok());
    }

    #[test]
    fn cost_breaker_freshness_halts_after_stale_window_despite_deferrals() {
        let dir = test_dir("cost_breaker_stale");
        let shm_path = dir.join("bbo_shm");
        let mut cfg = base_live_test_cfg(&dir, &shm_path);
        cfg.cost_breaker_eval_interval_ms = 60_000;
        cfg.max_cost_breaker_stale_ms = 180_000;
        assert!(cfg.validate().is_ok());
        let mut engine = ArcusRhTurnoverEngine::new_live(cfg.clone()).unwrap();
        let base = 1_000_000_u64;
        assert!(!engine.enforce_cost_breaker_freshness(base + 180_000, base));
        assert!(!engine.is_halted());
        // A completed evaluation resets the window.
        engine
            .evaluate_reconciled_cost_breaker(base + 170_000, 0.0, 0.0)
            .unwrap();
        assert!(!engine.enforce_cost_breaker_freshness(base + 349_000, base));
        // Repeated deferrals do not advance it; past the window the engine halts.
        assert!(engine.enforce_cost_breaker_freshness(base + 350_001, base));
        assert_eq!(
            engine.halt_reason(),
            Some(aleph_tx::strategy::arcus_rh_turnover::HaltReason::CostBreakerStale)
        );

        let mut bad = cfg;
        bad.max_cost_breaker_stale_ms = bad.cost_breaker_eval_interval_ms - 1;
        assert!(bad.validate().is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cost_breaker_stale_hedges_pending_fill_and_cancels_before_halting() {
        use futures::{SinkExt, StreamExt};
        use tokio::net::TcpListener;
        use tokio_tungstenite::{accept_async, tungstenite::Message};

        let dir = test_dir("cost_breaker_stale_hedges_pending");
        let shm_path = dir.join("bbo.shm");
        let now_ns = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        )
        .unwrap();
        let now_us = now_ns / 1_000;
        write_test_shm_file(
            &shm_path,
            1005,
            7,
            8,
            Some((99.98, 100.02, 5.0, 5.0, now_ns)),
            Some((99.99, 100.01, 5.0, 5.0, now_ns)),
        );

        let mut cfg = base_live_test_cfg(&dir, &shm_path);
        cfg.cost_breaker_eval_interval_ms = 60;
        cfg.max_cost_breaker_stale_ms = 60;
        cfg.poll_interval_ms = 500;
        cfg.hedge_delay_ms = 300;
        cfg.validate_live_canary(true).unwrap();

        let server = spawn_fake_venue(FakeVenueState {
            arcus_equity: 250.0,
            rh_equity: 250.0,
            rh_tx_time: 100,
            rh_fill_qty_on_send: 0.25,
            advance_rh_tx_on_send: true,
            ..Default::default()
        })
        .await;
        let st_for_ws = server.state.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_url = format!("ws://{}", listener.local_addr().unwrap());

        let ws_task = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let mut ws = accept_async(stream).await.unwrap();
            let _ = ws
                .send(Message::Text(
                    json!({ "type": "connected", "connection_id": "conn-stale" })
                        .to_string()
                        .into(),
                ))
                .await;
            for _ in 0..4 {
                if let Some(Ok(Message::Text(txt))) = ws.next().await {
                    let v: serde_json::Value = serde_json::from_str(&txt).unwrap_or_default();
                    let ack = match v["channel"].as_str().unwrap_or("") {
                        "orders" => json!({
                            "type": "subscribed", "channel": "orders",
                            "contents": { "isSnapshot": true, "lastSequenceId": 100, "openOrders": [], "recentClosedOrders": [] }
                        }),
                        "userFills" => json!({
                            "type": "subscribed", "channel": "userFills",
                            "contents": { "isSnapshot": true, "fills": [] }
                        }),
                        "positions" => json!({
                            "type": "subscribed", "channel": "positions",
                            "contents": { "isSnapshot": true, "lastSequenceId": 100, "positions": {} }
                        }),
                        _ => json!({
                            "type": "subscribed", "channel": "account",
                            "contents": {
                                "isSnapshot": true, "accountIndex": 0, "accountEquity": "250.0",
                                "freeCollateral": "250.0", "netQuoteBalance": "250.0", "lastSequenceId": 100
                            }
                        }),
                    };
                    let _ = ws.send(Message::Text(ack.to_string().into())).await;
                }
            }
            // Wait past max_cost_breaker_stale_ms (60 ms) while loop is sleeping on ws_rx,
            // then deliver a passive maker fill so CostBreakerStale trips with a queued hedge.
            tokio::time::sleep(Duration::from_millis(120)).await;
            {
                let mut s = st_for_ws.lock().await;
                s.arcus_pos = 0.25;
            }
            let _ = ws
                .send(Message::Text(
                    json!({
                        "type": "channel_data",
                        "channel": "userFills",
                        "isSnapshot": false,
                        "contents": [{
                            "tradeId": "tr-stale-pending",
                            "orderId": "oid-stale-1",
                            "clientId": "a-0001-000000000001",
                            "marketId": 1,
                            "side": "BUY",
                            "size": "0.25",
                            "price": "99.99",
                            "fee": "0",
                            "role": "MAKER",
                            "createdAt": now_us + 120_000,
                            "sequenceNumber": 101
                        }]
                    })
                    .to_string()
                    .into(),
                ))
                .await;
            tokio::time::sleep(Duration::from_millis(300)).await;
        });

        let api = HttpFakeVenueApi::new(server.base_url.clone());
        let err = run_canary_live_with_api(
            &cfg,
            true,
            &api,
            std::future::pending::<&'static str>(),
            CanaryLoopOptions {
                fills_min_interval_ms: 5_000,
                hedge_verify_initial_delay_ms: Some(0),
                hedge_verify_max_attempts: 2,
                hedge_verify_retry_ms: 5,
                private_ws_enabled: true,
                private_ws_url_override: Some(ws_url),
                ..Default::default()
            },
        )
        .await
        .expect_err("stale breaker must halt after dispatching the pending RH hedge");
        let _ = ws_task.await;
        assert!(err.to_string().contains("CostBreakerStale"), "{err}");

        let st = server.state.lock().await;
        let send_tx_count = st
            .seen_paths
            .iter()
            .filter(|p| p.starts_with("POST /api/v1/sendTx"))
            .count();
        assert_eq!(
            send_tx_count, 1,
            "CostBreakerStale must dispatch the pending RH hedge instead of stranding it: {:?}",
            st.seen_paths
        );
        assert!(
            (st.rh_pos + 0.25).abs() < 1e-9,
            "Lighter-RH must hedge -0.25 before halt, got {}",
            st.rh_pos
        );
        drop(st);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn outer_daily_loss_breach_hedges_pending_fill_before_halting() {
        use futures::{SinkExt, StreamExt};
        use tokio::net::TcpListener;
        use tokio_tungstenite::{accept_async, tungstenite::Message};

        let dir = test_dir("outer_daily_loss_hedges_pending");
        let shm_path = dir.join("bbo.shm");
        let now_ns = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        )
        .unwrap();
        let now_us = now_ns / 1_000;
        write_test_shm_file(
            &shm_path,
            1005,
            7,
            8,
            Some((99.98, 100.02, 5.0, 5.0, now_ns)),
            Some((99.99, 100.01, 5.0, 5.0, now_ns)),
        );

        let mut cfg = base_live_test_cfg(&dir, &shm_path);
        cfg.poll_interval_ms = 500;
        cfg.hedge_delay_ms = 300;
        cfg.validate_live_canary(true).unwrap();

        let server = spawn_fake_venue(FakeVenueState {
            arcus_equity: 250.0,
            rh_equity: 250.0,
            rh_tx_time: 100,
            rh_fill_qty_on_send: 0.25,
            advance_rh_tx_on_send: true,
            ..Default::default()
        })
        .await;
        let st_for_ws = server.state.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_url = format!("ws://{}", listener.local_addr().unwrap());

        let ws_task = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let mut ws = accept_async(stream).await.unwrap();
            let _ = ws
                .send(Message::Text(
                    json!({ "type": "connected", "connection_id": "conn-dl" })
                        .to_string()
                        .into(),
                ))
                .await;
            for _ in 0..4 {
                if let Some(Ok(Message::Text(txt))) = ws.next().await {
                    let v: serde_json::Value = serde_json::from_str(&txt).unwrap_or_default();
                    let ack = match v["channel"].as_str().unwrap_or("") {
                        "orders" => json!({
                            "type": "subscribed", "channel": "orders",
                            "contents": { "isSnapshot": true, "lastSequenceId": 100, "openOrders": [], "recentClosedOrders": [] }
                        }),
                        "userFills" => json!({
                            "type": "subscribed", "channel": "userFills",
                            "contents": { "isSnapshot": true, "fills": [] }
                        }),
                        "positions" => json!({
                            "type": "subscribed", "channel": "positions",
                            "contents": { "isSnapshot": true, "lastSequenceId": 100, "positions": {} }
                        }),
                        _ => json!({
                            "type": "subscribed", "channel": "account",
                            "contents": {
                                "isSnapshot": true, "accountIndex": 0, "accountEquity": "250.0",
                                "freeCollateral": "250.0", "netQuoteBalance": "250.0", "lastSequenceId": 100
                            }
                        }),
                    };
                    let _ = ws.send(Message::Text(ack.to_string().into())).await;
                }
            }
            // Drop unified equity 500 -> 450 (-10% against the 5% limit) together with a
            // passive maker fill, so the outer DailyLossGuard trips while the hedge is queued.
            tokio::time::sleep(Duration::from_millis(120)).await;
            {
                let mut s = st_for_ws.lock().await;
                s.arcus_pos = 0.25;
                s.rh_equity = 200.0;
            }
            let _ = ws
                .send(Message::Text(
                    json!({
                        "type": "channel_data",
                        "channel": "userFills",
                        "isSnapshot": false,
                        "contents": [{
                            "tradeId": "tr-dl-pending",
                            "orderId": "oid-dl-1",
                            "clientId": "a-0001-000000000001",
                            "marketId": 1,
                            "side": "BUY",
                            "size": "0.25",
                            "price": "99.99",
                            "fee": "0",
                            "role": "MAKER",
                            "createdAt": now_us + 120_000,
                            "sequenceNumber": 101
                        }]
                    })
                    .to_string()
                    .into(),
                ))
                .await;
            tokio::time::sleep(Duration::from_millis(300)).await;
        });

        let api = HttpFakeVenueApi::new(server.base_url.clone());
        let err = run_canary_live_with_api(
            &cfg,
            true,
            &api,
            std::future::pending::<&'static str>(),
            CanaryLoopOptions {
                fills_min_interval_ms: 5_000,
                hedge_verify_initial_delay_ms: Some(0),
                hedge_verify_max_attempts: 2,
                hedge_verify_retry_ms: 5,
                private_ws_enabled: true,
                private_ws_url_override: Some(ws_url),
                valuation_refresh_interval_ms: 20,
                ..Default::default()
            },
        )
        .await
        .expect_err("daily loss breach must halt after dispatching the pending RH hedge");
        let _ = ws_task.await;
        assert!(err.to_string().contains("daily loss limit"), "{err}");
        let dl_raw: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&cfg.daily_loss_state_path).unwrap()).unwrap();
        assert_eq!(dl_raw["breached"], true);

        let st = server.state.lock().await;
        let send_tx_count = st
            .seen_paths
            .iter()
            .filter(|p| p.starts_with("POST /api/v1/sendTx"))
            .count();
        assert_eq!(
            send_tx_count, 1,
            "a daily loss breach must dispatch the pending RH hedge instead of stranding it: {:?}",
            st.seen_paths
        );
        assert!(
            (st.rh_pos + 0.25).abs() < 1e-9,
            "Lighter-RH must hedge -0.25 before halt, got {}",
            st.rh_pos
        );
        drop(st);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pretrade_pipeline_blocks_entries_and_always_admits_reducing_orders() {
        use aleph_tx::execution::{RiskBlockReason, RiskVerdict};
        let dir = test_dir("pretrade_pipeline");
        let shm_path = dir.join("bbo.shm");
        let cfg = base_live_test_cfg(&dir, &shm_path);
        let max_inv = cfg.max_inventory_usd;
        let mut engine = ArcusRhTurnoverEngine::new(cfg).unwrap();
        let mut pipe = PreTradeRiskPipeline::new(max_inv).unwrap();
        let px = 100.0;
        let eval = |pipe: &mut PreTradeRiskPipeline,
                    engine: &ArcusRhTurnoverEngine,
                    reducing: bool,
                    t_ms: u64,
                    dl: bool,
                    dms: bool,
                    budget: bool,
                    ws: bool| {
            let input = pretrade_risk_input(
                reducing,
                engine,
                OrderSide::Buy,
                px,
                Duration::from_millis(t_ms),
                dl,
                dms,
                budget,
                ws,
                pipe,
            );
            pipe.evaluate(&input)
        };

        // Flat engine: an entry within every limit is admitted.
        assert!(eval(&mut pipe, &engine, false, 1, false, true, true, false).is_allowed());
        // Each shared gate blocks a risk-increasing entry.
        assert_eq!(
            eval(&mut pipe, &engine, false, 2, true, true, true, false),
            RiskVerdict::Blocked(RiskBlockReason::DailyLossBreached)
        );
        assert_eq!(
            eval(&mut pipe, &engine, false, 3, false, false, true, false),
            RiskVerdict::Blocked(RiskBlockReason::DmsInvalid)
        );
        assert_eq!(
            eval(&mut pipe, &engine, false, 4, false, true, false, false),
            RiskVerdict::Blocked(RiskBlockReason::RateBudgetBlocked)
        );
        // WS recovery puts the pipeline in reduce-only until the barrier clears.
        assert_eq!(
            eval(&mut pipe, &engine, false, 5, false, true, true, true),
            RiskVerdict::Blocked(RiskBlockReason::DefensiveModeActive(
                DefensiveMode::ReduceOnly
            ))
        );
        assert!(eval(&mut pipe, &engine, false, 6, false, true, true, false).is_allowed());

        // Worst-case position above max_inventory_usd blocks the entry.
        let over_qty = (max_inv / px) + 1.0;
        engine
            .reconcile_positions(1_000, over_qty, -over_qty)
            .unwrap();
        assert_eq!(
            eval(&mut pipe, &engine, false, 7, false, true, true, false),
            RiskVerdict::Blocked(RiskBlockReason::ExposureCapExceeded)
        );

        // A reducing order passes every pipeline gate, even all at once.
        assert!(eval(&mut pipe, &engine, true, 8, true, false, false, true).is_allowed());

        // A clock regression latches: entries stay blocked, reducing orders still pass.
        assert_eq!(
            eval(&mut pipe, &engine, false, 1, false, true, true, false),
            RiskVerdict::Blocked(RiskBlockReason::ClockRegression)
        );
        assert!(eval(&mut pipe, &engine, true, 9, false, true, true, false).is_allowed());
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn apply_arcus_fill_and_ws_terminal_refuse_cross_order_identity_conflict() {
        use aleph_tx::exchanges::arcus::private_ws::ArcusWsOrder;

        let dir = test_dir("oms_p1_conflict");
        let jpath = dir.join("j.ndjson");
        let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
        let cfg = ArcusRhTurnoverConfig {
            entry_edge_bps: -1.0,
            fx_drag_bps: 0.0,
            ..Default::default()
        };
        let mut engine = ArcusRhTurnoverEngine::new_live(cfg).unwrap();
        let mut oms = ArcusMakerOms::new();
        let mut budget =
            ArcusThreePoolBudget::new(0, 0.0, ArcusColdStartPacerConfig::default()).unwrap();
        let srv = spawn_fake_venue(FakeVenueState::default()).await;
        let api = HttpFakeVenueApi::new(srv.base_url.clone());

        let step = engine
            .on_book(
                1_000,
                VenueBook {
                    bid_px: 99.98,
                    ask_px: 100.02,
                    bid_sz: 5.0,
                    ask_sz: 5.0,
                    source_ms: 1_000,
                    receipt_ms: 1_000,
                },
                VenueBook {
                    bid_px: 99.99,
                    ask_px: 100.01,
                    bid_sz: 5.0,
                    ask_sz: 5.0,
                    source_ms: 1_000,
                    receipt_ms: 1_000,
                },
            )
            .unwrap();
        let mut buy_seq = None;
        let mut sell_seq = None;
        for act in step.quote_slice().iter().flatten() {
            if let QuoteActionKind::PlacePostOnly {
                side,
                price,
                qty,
                order_seq,
            } = *act
            {
                let cid = format_arcus_client_id(1, order_seq).unwrap();
                journal
                    .append(
                        &turnover_intent_open_record(
                            &cid,
                            ARCUS_JOURNAL_VENUE,
                            1,
                            "arcus_alo_maker",
                            side,
                            qty,
                            price,
                            1_000,
                        )
                        .unwrap(),
                    )
                    .unwrap();
                oms.on_place_submit(order_seq, side, cid.clone(), cid, price, qty, 1_000);
                match side {
                    OrderSide::Buy => {
                        oms.on_place_receipt(order_seq, 200, Some("ord-A".to_owned()), "OPEN");
                        buy_seq = Some((order_seq, qty, price));
                    }
                    OrderSide::Sell => {
                        oms.on_place_receipt(order_seq, 202, None, "ACK");
                        sell_seq = Some((order_seq, qty, price));
                    }
                }
            }
        }
        let (seq_a, qty_a, px_a) = buy_seq.expect("buy slot A");
        let (seq_b, qty_b, _px_b) = sell_seq.expect("sell slot B");
        let cid_a = oms.get(seq_a).unwrap().client_id.clone();
        let cid_b = oms.get(seq_b).unwrap().client_id.clone();

        // Snapshot engine slot worst-case reservations before conflict.
        let (worst_long_before, worst_short_before) = engine.arc_worst_case_bounds();
        assert!((worst_long_before - qty_a).abs() < 1e-9);
        assert!((worst_short_before + qty_b).abs() < 1e-9);

        // Codex P1 fixture: fill names order B's client_id and order A's order_id.
        let mut seen = HashSet::new();
        apply_arcus_fill(
            1,
            &ArcusFillSnap {
                trade_id: "tr-conflict-1".to_owned(),
                order_id: "ord-A".to_owned(),
                client_id: Some(cid_b.clone()),
                market_id: 1,
                side: OrderSide::Buy,
                qty: qty_a,
                price: px_a,
                fee_usd: Some(0.0),
                created_at_us: 1_700_000_000_000_000,
            },
            &mut engine,
            &mut oms,
            &mut journal,
            &mut seen,
        )
        .unwrap();

        // Neither A nor B may be released or shrunk in ArcusMakerOms; both flagged for reconciliation.
        assert_eq!(oms.len(), 2);
        assert!(oms.reserved_qty(seq_a).is_some_and(|r| r > Decimal::ZERO));
        assert!(oms.reserved_qty(seq_b).is_some_and(|r| r > Decimal::ZERO));
        assert!(oms.needs_reconciliation(seq_a));
        assert!(oms.needs_reconciliation(seq_b));
        assert_eq!(oms.due_reconcile_seqs(2_000, true), vec![seq_a, seq_b]);

        // No terminal journal record written for either order!
        let jraw = fs::read_to_string(&jpath).unwrap();
        assert!(
            !jraw.contains("intent_terminal"),
            "conflict must not write any terminal journal record: {jraw}"
        );

        // Confirmed fill exposure STILL updates & queues RH hedge, while matched_seq=None preserves
        // slot A's worst-case reservation (confirmed_pos + slot_a = 2 * qty_a).
        assert!((engine.metrics().arc_confirmed_pos - qty_a).abs() < 1e-9);
        assert_eq!(engine.metrics().pending_hedge_count, 1);
        let (worst_long_after, worst_short_after) = engine.arc_worst_case_bounds();
        assert!((worst_long_after - 2.0 * qty_a).abs() < 1e-9);
        assert!((worst_short_after - (qty_a - qty_b)).abs() < 1e-9);

        // Conflicting WS terminal update (client_id -> B, order_id -> A) also refuses release & journal.
        let ws_conflict: ArcusWsOrder = serde_json::from_value(json!({
            "orderId": "ord-A", "clientId": cid_b, "marketId": 1, "side": "BUY",
            "status": "CANCELED", "price": "100.0",
            "originalSize": "1.0", "remainingSize": "1.0",
        }))
        .unwrap();
        apply_ws_order_update(
            &api,
            &mut budget,
            &mut engine,
            &mut oms,
            &mut journal,
            &ws_conflict,
            3_000,
            false,
        )
        .await
        .unwrap();
        assert_eq!(oms.len(), 2);
        let jraw2 = fs::read_to_string(&jpath).unwrap();
        assert!(!jraw2.contains("intent_terminal"));

        // Regression: consistent-ID fill on A and single-ID WS terminal on B release both & journal.
        apply_arcus_fill(
            1,
            &ArcusFillSnap {
                trade_id: "tr-clean-a".to_owned(),
                order_id: "ord-A".to_owned(),
                client_id: Some(cid_a),
                market_id: 1,
                side: OrderSide::Buy,
                qty: qty_a,
                price: px_a,
                fee_usd: Some(0.0),
                created_at_us: 1_700_000_000_001_000,
            },
            &mut engine,
            &mut oms,
            &mut journal,
            &mut seen,
        )
        .unwrap();
        assert!(oms.get(seq_a).is_none());

        let ws_clean_b: ArcusWsOrder = serde_json::from_value(json!({
            "orderId": "ord-B", "clientId": cid_b, "marketId": 1, "side": "SELL",
            "status": "CANCELED", "price": "100.01",
            "originalSize": format!("{qty_b}"), "remainingSize": format!("{qty_b}"),
        }))
        .unwrap();
        apply_ws_order_update(
            &api,
            &mut budget,
            &mut engine,
            &mut oms,
            &mut journal,
            &ws_clean_b,
            4_000,
            false,
        )
        .await
        .unwrap();
        assert!(oms.is_empty());
        let jraw3 = fs::read_to_string(&jpath).unwrap();
        assert_eq!(
            jraw3.matches("\"intent_terminal\"").count(),
            2,
            "expected two terminal journal records after clean release: {jraw3}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_reports_separated_live_0ms_and_replay_330ms_delays_and_usdg_depeg_guard() {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let cfg_path = manifest_dir.join("examples/arcus_rh_turnover_canary.toml");
        let check = run_check(&cfg_path).unwrap();
        assert_eq!(check["live_hedge_dispatch_delay_ms"], 0);
        assert_eq!(check["replay_hedge_delay_ms"], 330);

        let caps = audited_execution_capabilities();
        let arc_cap = caps
            .iter()
            .find(|c| {
                c.venue_id == "arcus"
                    && c.tier == "level_0"
                    && c.asset_scope == CapabilityAssetScope::Equity
            })
            .unwrap();
        let rh_cap = caps
            .iter()
            .find(|c| c.venue_id == "lighter_robinhood" && c.tier == "standard")
            .unwrap();

        let allowed_pairs = if arc_cap
            .settlement_currency
            .eq_ignore_ascii_case(rh_cap.settlement_currency)
        {
            Vec::new()
        } else {
            vec![(
                arc_cap.settlement_currency.to_owned(),
                rh_cap.settlement_currency.to_owned(),
            )]
        };
        let mut policy = CrossStablecoinHedgePolicy {
            allowed_pairs,
            ..Default::default()
        };
        policy.tail_risk.depeg_reduce_only_bps = 30.0;
        policy.tail_risk.depeg_halt_bps = 60.0;
        let now_ms = 1_800_000_000_000_u64;
        let venues = [
            aleph_tx::strategy::tail_risk::VenueMarginSnapshot {
                venue: "arcus".to_owned(),
                collateral_asset: "USDG".to_owned(),
                equity_usd: 250.0,
                margin_used_usd: 0.0,
                liquidation_distance_bps: None,
                adl_level: aleph_tx::strategy::tail_risk::AdlRiskLevel::Low,
            },
            aleph_tx::strategy::tail_risk::VenueMarginSnapshot {
                venue: "lighter_robinhood".to_owned(),
                collateral_asset: "USDG".to_owned(),
                equity_usd: 250.0,
                margin_used_usd: 0.0,
                liquidation_distance_bps: None,
                adl_level: aleph_tx::strategy::tail_risk::AdlRiskLevel::Low,
            },
        ];
        // Healthy USDG + USDC pegs -> Allow.
        let healthy_pegs = [
            aleph_tx::strategy::tail_risk::StablecoinPegSample {
                asset: "USDG".to_owned(),
                price_usd: 1.0,
                available_at_ms: now_ms,
            },
            aleph_tx::strategy::tail_risk::StablecoinPegSample {
                asset: "USDG".to_owned(),
                price_usd: 1.0,
                available_at_ms: now_ms,
            },
            aleph_tx::strategy::tail_risk::StablecoinPegSample {
                asset: "USDC".to_owned(),
                price_usd: 1.0,
                available_at_ms: now_ms,
            },
            aleph_tx::strategy::tail_risk::StablecoinPegSample {
                asset: "USDC".to_owned(),
                price_usd: 1.0,
                available_at_ms: now_ms,
            },
        ];
        let ok_eval = select_execution_topology_with_policy(
            arc_cap,
            rh_cap,
            false,
            now_ms,
            &venues,
            &healthy_pegs,
            &policy,
        )
        .unwrap();
        assert_eq!(
            ok_eval.action,
            aleph_tx::strategy::tail_risk::TailRiskAction::Normal
        );

        // 40 bp USDG depeg -> ReduceOnly; 70 bp USDG depeg -> HaltAndFlatten.
        let mut depeg_ro = healthy_pegs.clone();
        depeg_ro[0].price_usd = 0.9960;
        let ro_eval = select_execution_topology_with_policy(
            arc_cap, rh_cap, false, now_ms, &venues, &depeg_ro, &policy,
        )
        .unwrap();
        assert_eq!(
            ro_eval.action,
            aleph_tx::strategy::tail_risk::TailRiskAction::ReduceOnly
        );

        let mut depeg_halt = healthy_pegs;
        depeg_halt[0].price_usd = 0.9930;
        let halt_eval = select_execution_topology_with_policy(
            arc_cap,
            rh_cap,
            false,
            now_ms,
            &venues,
            &depeg_halt,
            &policy,
        )
        .unwrap();
        assert_eq!(
            halt_eval.action,
            aleph_tx::strategy::tail_risk::TailRiskAction::HaltAndFlatten
        );
    }

    #[test]
    fn config_backward_compatibility_and_new_isolation_quota_fields() {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let example_path = manifest_dir.join("examples/arcus_rh_turnover_canary.toml");
        let base_cfg = load_config(&example_path).unwrap();
        assert_eq!(base_cfg.rh_shared_quota_dir, None);
        assert!(base_cfg.forbidden_shared_l1_addresses.is_empty());

        let base_check = run_check(&example_path).unwrap();
        assert!(base_check["rh_shared_quota_dir"].is_null());
        assert_eq!(base_check["forbidden_shared_l1_addresses_count"], 0);

        let dir = test_dir("cfg_compat");
        let quota_dir = dir.join("rh_quota");
        let raw = fs::read_to_string(&example_path).unwrap();
        let extended = format!(
            "{raw}\nrh_shared_quota_dir = \"{}\"\nforbidden_shared_l1_addresses = [\"0xAbCdEf0123456789aBcDeF0123456789AbCdEf01\"]\n",
            quota_dir.display()
        );
        let ext_path = dir.join("extended.toml");
        fs::write(&ext_path, extended).unwrap();

        let ext_cfg = load_config(&ext_path).unwrap();
        assert_eq!(
            ext_cfg.rh_shared_quota_dir.as_deref(),
            Some(quota_dir.as_path())
        );
        assert_eq!(
            ext_cfg.forbidden_shared_l1_addresses,
            vec!["0xAbCdEf0123456789aBcDeF0123456789AbCdEf01".to_owned()]
        );

        let ext_check = run_check(&ext_path).unwrap();
        assert_eq!(
            ext_check["rh_shared_quota_dir"].as_str().unwrap(),
            quota_dir.to_string_lossy()
        );
        assert_eq!(ext_check["forbidden_shared_l1_addresses_count"], 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rh_shared_quota_dir_wires_cross_process_flock_backing() {
        let dir = test_dir("rh_shared_quota_wiring");
        let mut cfg = ArcusRhTurnoverConfig::default();

        // Without rh_shared_quota_dir, no shared backing is attached.
        let unshared = build_rh_budget(&cfg).unwrap();
        assert!(unshared.shared_backing().is_none());

        // Empty path fails closed.
        cfg.rh_shared_quota_dir = Some(PathBuf::from("   "));
        assert!(build_rh_budget(&cfg).is_err());

        // Valid dir attaches lighter_{rest,create,cancel,modify}.qta and shares state across instances.
        let quota_dir = dir.join("quota");
        cfg.rh_shared_quota_dir = Some(quota_dir.clone());
        let mut budget_a = build_rh_budget(&cfg).unwrap();
        let mut budget_b = build_rh_budget(&cfg).unwrap();
        assert!(budget_a.shared_backing().is_some());
        assert!(quota_dir.join("lighter_rest.qta").exists());
        assert!(quota_dir.join("lighter_create.qta").exists());
        assert!(quota_dir.join("lighter_cancel.qta").exists());
        assert!(quota_dir.join("lighter_modify.qta").exists());

        let now_ms = 1_700_000_000_000_u64;
        // Exhaust soft_entry_cap (45) via budget_a; budget_b must immediately observe it via flock.
        assert!(
            budget_a
                .admit(now_ms, OrderIntentClass::RiskIncreasingEntry, 45)
                .is_allowed()
        );
        budget_a.record_dispatch(now_ms, 45);
        assert!(
            !budget_b
                .admit(now_ms + 10, OrderIntentClass::RiskIncreasingEntry, 1)
                .is_allowed()
        );
        // Exempt reduce-only exit remains allowed even when soft cap is full.
        assert!(
            budget_b
                .admit(now_ms + 10, OrderIntentClass::ReduceOnlyExit, 1)
                .is_allowed()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn l1_address_isolation_rejects_shared_or_empty_and_allows_distinct() {
        // Empty forbidden list allows any address (including empty).
        assert!(validate_l1_address_isolation("", &[]).is_ok());
        assert!(
            validate_l1_address_isolation("0x1111111111111111111111111111111111111111", &[])
                .is_ok()
        );

        let forbidden = vec!["  0xAbCdEf0123456789aBcDeF0123456789AbCdEf01 ".to_owned()];

        // Empty / whitespace own address fails closed when forbidden list is non-empty.
        assert!(validate_l1_address_isolation("", &forbidden).is_err());
        assert!(validate_l1_address_isolation("   ", &forbidden).is_err());

        // Case-insensitive + trimmed match fails closed.
        assert!(
            validate_l1_address_isolation("0xabcdef0123456789abcdef0123456789abcdef01", &forbidden)
                .is_err()
        );
        assert!(
            validate_l1_address_isolation(
                "  0xABCDEF0123456789ABCDEF0123456789ABCDEF01\t",
                &forbidden
            )
            .is_err()
        );

        // Empty entry inside forbidden list fails closed.
        assert!(
            validate_l1_address_isolation(
                "0x2222222222222222222222222222222222222222",
                &["".to_owned()]
            )
            .is_err()
        );

        // Distinct L1 address is allowed.
        assert!(
            validate_l1_address_isolation("0x2222222222222222222222222222222222222222", &forbidden)
                .is_ok()
        );
    }

    #[test]
    fn env_l1_isolation_fails_closed_when_lighter_l1_missing_and_forbidden_configured() {
        let dir = test_dir("env_l1_isolation");
        let shm_path = dir.join("bbo.shm");
        let mut cfg = base_live_test_cfg(&dir, &shm_path);
        let arc_addr = "0x2222222222222222222222222222222222222222";
        let forbidden_addr = "0xAbCdEf0123456789aBcDeF0123456789AbCdEf01";

        // Empty forbidden list allows missing LIGHTER_L1_ADDRESS for backward compatibility.
        let mut env_map = HashMap::new();
        assert!(validate_env_l1_isolation(&cfg, arc_addr, &env_map).is_ok());

        // Non-empty forbidden list must fail closed when LIGHTER_L1_ADDRESS is missing.
        cfg.forbidden_shared_l1_addresses = vec![forbidden_addr.to_owned()];
        let err = validate_env_l1_isolation(&cfg, arc_addr, &env_map).unwrap_err();
        assert!(
            err.to_string().contains("LIGHTER_L1_ADDRESS"),
            "expected missing LIGHTER_L1_ADDRESS error, got {err}"
        );

        // Whitespace LIGHTER_L1_ADDRESS also fails closed.
        env_map.insert("LIGHTER_L1_ADDRESS".to_owned(), "   \t".to_owned());
        let err = validate_env_l1_isolation(&cfg, arc_addr, &env_map).unwrap_err();
        assert!(
            err.to_string().contains("LIGHTER_L1_ADDRESS"),
            "expected whitespace LIGHTER_L1_ADDRESS error, got {err}"
        );

        // Matching forbidden LIGHTER_L1_ADDRESS fails closed.
        env_map.insert(
            "LIGHTER_L1_ADDRESS".to_owned(),
            forbidden_addr.to_ascii_lowercase(),
        );
        let err = validate_env_l1_isolation(&cfg, arc_addr, &env_map).unwrap_err();
        assert!(
            err.to_string().contains("forbidden shared L1 address"),
            "expected forbidden shared L1 error, got {err}"
        );

        // Distinct non-empty arc_addr and LIGHTER_L1_ADDRESS succeed.
        env_map.insert(
            "LIGHTER_L1_ADDRESS".to_owned(),
            "0x3333333333333333333333333333333333333333".to_owned(),
        );
        assert!(validate_env_l1_isolation(&cfg, arc_addr, &env_map).is_ok());

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn canary_live_startup_rejects_forbidden_shared_l1_address_fail_closed() {
        let dir = test_dir("l1_isolation_live");
        let shm_path = dir.join("bbo.shm");
        write_test_shm_file(&shm_path, 1005, 7, 8, None, None);
        let mut cfg = base_live_test_cfg(&dir, &shm_path);
        // HttpFakeVenueApi uses 0x1111...1111; configure it (uppercase) in forbidden list.
        cfg.forbidden_shared_l1_addresses =
            vec!["0X1111111111111111111111111111111111111111".to_owned()];
        let api = HttpFakeVenueApi::new("http://127.0.0.1:0".to_owned());
        let err = run_canary_live_with_api(
            &cfg,
            true,
            &api,
            std::future::pending(),
            CanaryLoopOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("forbidden shared L1 address"),
            "unexpected error: {err}"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
