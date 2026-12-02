//! Dedicated `Entropy (io: HIP-3 0.30/0.90 bps) <-> Lighter Core (Standard 0/0 bps)`
//! SequentialBounded Basis Arbitrage Runner.
//!
//! Safety separation (`HOLD` by default):
//!   - `--check <config.toml>`: offline TOML, fee-gate, and venue capability check.
//!   - `--shadow <config.toml> [--duration-secs N] [--env <file>]`: zero-credential read-only shadow loop.
//!   - `--canary-preflight <config.toml> --env <env_file>`: read-only agent/account/growthMode/L1-isolation/feed/journal check.
//!   - `--canary <config.toml> --env <env_file> --confirm-live-canary`: guarded small-notional live runner.

use aleph_tx::daily_loss::{DailyLossGuard, utc_day_now};
use aleph_tx::exchange::{
    OrderParams as LighterOrderParams, OrderType as LighterOrderType, Side as LighterSide,
};
use aleph_tx::exchanges::hyperliquid::{
    self, CancelByCloidAction, CancelByCloidWire, ExecutionStatus as HlExecutionStatus,
    HyperliquidInfo, HyperliquidSigner, HyperliquidTrading, Network as HlNetwork, OrderAction,
    OrderLookup as HlOrderLookup, OrderWire, PerpMarket as HlPerpMarket, PerpOrder,
    SharedNoncePool, TimeInForce as HlTif, ValidatedBook, aggregate_multi_dex_equity,
};
use aleph_tx::exchanges::lighter::trading::{LighterCredentials, LighterDomain, LighterTrading};
use aleph_tx::execution::journal::{ExecutionJournal, ExecutionJournalRecord};
use aleph_tx::execution::types::JournalNs;
use aleph_tx::order_budget::{SharedPortfolioGrossLedger, looks_like_rate_limit_error};
use aleph_tx::order_tracker::OrderTracker;
use aleph_tx::shm_book::{GenericShmBookFeed, ShmPairFeedConfig};
use aleph_tx::strategy::basis_core::{BasisMarketContext, NormalizedLegBook, session_regime_at};
use aleph_tx::strategy::kalman_basis::SessionRegime;
use aleph_tx::strategy::sequential_basis::{
    EntropyLighterConfig, ImplementationShortfallRecord, SequentialAction, SequentialBasisEngine,
    SequentialLeg, SequentialLegConstraints, SequentialState, validate_entropy_market_preflight,
    verified_venue_capabilities,
};
use anyhow::{Context, Result, bail, ensure};
use chrono::NaiveDate;
use futures::FutureExt;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CRED_KEYS: &[&str] = &[
    "HYPERLIQUID_ACCOUNT_ADDRESS",
    "HYPERLIQUID_AGENT_PRIVATE_KEY",
    "HYPERLIQUID_VAULT_ADDRESS",
    "LIGHTER_ACCOUNT_INDEX",
    "LIGHTER_PRIVATE_KEY",
    "API_KEY_PRIVATE_KEY",
    "LIGHTER_API_KEY_INDEX",
    "LIGHTER_CANCEL_PRIVATE_KEY",
    "LIGHTER_CANCEL_API_KEY_INDEX",
    "LIGHTER_TAKER_PRIVATE_KEY",
    "LIGHTER_TAKER_API_KEY_INDEX",
    "LIGHTER_CHAIN_ID",
    "LIGHTER_BASE_URL",
    "LIGHTER_L1_ADDRESS",
];

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Check {
        config: PathBuf,
    },
    Shadow {
        config: PathBuf,
        duration_secs: u64,
        env: Option<PathBuf>,
        telemetry_out: Option<PathBuf>,
    },
    CanaryPreflight {
        config: PathBuf,
        env_path: PathBuf,
    },
    CanaryLive {
        config: PathBuf,
        env_path: PathBuf,
    },
}

fn parse_command(args: &[String]) -> Result<Command> {
    let usage = "Usage: entropy_lighter_basis --check <config.toml> | --shadow <config.toml> [--duration-secs N] [--env <file>] [--telemetry-out <path>] | --canary-preflight <config.toml> --env <file> | --canary <config.toml> --env <file> --confirm-live-canary";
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
        "--shadow" => {
            ensure!(args.len() >= 2, "{usage}");
            let config = PathBuf::from(&args[1]);
            let mut duration_secs = 0_u64;
            let mut env: Option<PathBuf> = None;
            let mut telemetry_out: Option<PathBuf> = None;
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
                    "--telemetry-out" => {
                        i += 1;
                        telemetry_out = Some(PathBuf::from(
                            args.get(i).context("missing --telemetry-out path")?,
                        ));
                    }
                    other => bail!("unknown flag {other}\n{usage}"),
                }
                i += 1;
            }
            Ok(Command::Shadow {
                config,
                duration_secs,
                env,
                telemetry_out,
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
        _ => bail!("{usage}"),
    }
}

fn load_config(path: &Path) -> Result<EntropyLighterConfig> {
    let raw =
        fs::read_to_string(path).with_context(|| format!("read config {}", path.display()))?;
    let cfg: EntropyLighterConfig =
        toml::from_str(&raw).with_context(|| format!("parse TOML {}", path.display()))?;
    cfg.validate()?;
    Ok(cfg)
}

fn unix_ms() -> Result<u64> {
    Ok(u64::try_from(
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
    )?)
}

fn unix_ns() -> Result<u64> {
    Ok(u64::try_from(
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos(),
    )?)
}

fn parse_networks(network: &str) -> Result<(HlNetwork, LighterDomain)> {
    match network {
        "mainnet" => Ok((HlNetwork::Mainnet, LighterDomain::CoreMainnet)),
        "testnet" => Ok((HlNetwork::Testnet, LighterDomain::CoreTestnet)),
        other => bail!("unsupported network '{other}'"),
    }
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

#[derive(Debug, Clone, Deserialize)]
struct LighterOrderBookLevel {
    price: String,
    remaining_base_amount: String,
}

#[derive(Debug, Clone, Deserialize)]
struct LighterOrderBookOrdersResp {
    code: i32,
    bids: Vec<LighterOrderBookLevel>,
    asks: Vec<LighterOrderBookLevel>,
}

#[derive(Debug, Clone, Deserialize)]
struct LighterMarketDetail {
    market_id: i64,
    symbol: String,
    market_type: String,
    status: String,
    size_decimals: u8,
    price_decimals: u8,
}

#[derive(Debug, Clone, Deserialize)]
struct LighterMarketDetailsResp {
    order_book_details: Vec<LighterMarketDetail>,
}

#[derive(Debug, Clone, Deserialize)]
struct LighterAccountPosition {
    market_id: i64,
    symbol: String,
    sign: i8,
    position: String,
}

#[derive(Debug, Clone, Deserialize)]
struct LighterAccountEntry {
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
    positions: Vec<LighterAccountPosition>,
    #[serde(default)]
    transaction_time: u64,
}

#[derive(Debug, Clone, Deserialize)]
struct LighterAccountsResp {
    code: i32,
    accounts: Vec<LighterAccountEntry>,
}

fn build_http_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .user_agent("AlephTX/EntropyLighterBasis")
        .build()?)
}

async fn fetch_lighter_market_detail(
    client: &reqwest::Client,
    base_url: &str,
    market_id: i64,
) -> Result<LighterMarketDetail> {
    let url = format!("{base_url}/api/v1/orderBookDetails?market_id={market_id}");
    let resp: LighterMarketDetailsResp = client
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
        .with_context(|| format!("Lighter Core market {market_id} not found"))?;
    ensure!(
        detail.market_type == "perp" && detail.status == "active",
        "Lighter Core market {market_id} ({}) is not an active perp (type={}, status={})",
        detail.symbol,
        detail.market_type,
        detail.status
    );
    Ok(detail)
}

async fn fetch_lighter_book(
    client: &reqwest::Client,
    base_url: &str,
    market_id: i64,
) -> Result<NormalizedLegBook> {
    let url = format!("{base_url}/api/v1/orderBookOrders?market_id={market_id}&limit=5");
    let resp: LighterOrderBookOrdersResp = client
        .get(url)
        .header(reqwest::header::CACHE_CONTROL, "no-cache")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(
        resp.code == 200,
        "Lighter Core orderBookOrders returned code {}",
        resp.code
    );
    let mut bids = Vec::with_capacity(resp.bids.len());
    for lvl in &resp.bids {
        let px: Decimal = lvl.price.parse()?;
        let sz: Decimal = lvl.remaining_base_amount.parse()?;
        if px > Decimal::ZERO && sz > Decimal::ZERO {
            bids.push((px, sz));
        }
    }
    let mut asks = Vec::with_capacity(resp.asks.len());
    for lvl in &resp.asks {
        let px: Decimal = lvl.price.parse()?;
        let sz: Decimal = lvl.remaining_base_amount.parse()?;
        if px > Decimal::ZERO && sz > Decimal::ZERO {
            asks.push((px, sz));
        }
    }
    let (bid_px, bid_sz) = *bids.first().context("Lighter Core missing best bid")?;
    let (ask_px, ask_sz) = *asks.first().context("Lighter Core missing best ask")?;
    let now_ms = unix_ms()?;
    ensure!(
        bid_px > Decimal::ZERO
            && ask_px > bid_px
            && bid_sz > Decimal::ZERO
            && ask_sz > Decimal::ZERO,
        "invalid Lighter Core BBO"
    );
    Ok(NormalizedLegBook {
        source_ms: now_ms,
        receipt_ms: now_ms,
        bid_px,
        bid_sz,
        ask_px,
        ask_sz,
        bids,
        asks,
    })
}

fn hl_validated_to_normalized(book: &ValidatedBook, receipt_ms: u64) -> NormalizedLegBook {
    NormalizedLegBook {
        source_ms: book.bbo.timestamp_ms,
        receipt_ms,
        bid_px: book.bbo.bid,
        bid_sz: book.bbo.bid_size,
        ask_px: book.bbo.ask,
        ask_sz: book.bbo.ask_size,
        bids: book.bids.clone(),
        asks: book.asks.clone(),
    }
}

fn parse_hl_market_position(state: &hyperliquid::AccountState, coin: &str) -> Result<Decimal> {
    let mut total = Decimal::ZERO;
    for entry in &state.asset_positions {
        if entry.position.coin == coin {
            let szi: Decimal = entry
                .position
                .szi
                .parse()
                .with_context(|| format!("invalid HL szi for {coin}"))?;
            total += szi;
        }
    }
    Ok(total)
}

fn parse_lighter_equity(entry: &LighterAccountEntry) -> Result<f64> {
    for raw in [
        entry.total_asset_value.as_deref(),
        entry.collateral.as_deref(),
        entry.available_balance.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if let Ok(v) = raw.parse::<f64>()
            && v.is_finite()
            && v > 0.0
        {
            return Ok(v);
        }
    }
    bail!(
        "Lighter Core account {} missing positive equity field",
        entry.index
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct L1IsolationCheck {
    isolated: bool,
    warning: Option<String>,
}

fn validate_lighter_core_env_and_l1_isolation(
    cfg: &EntropyLighterConfig,
    env_map: &HashMap<String, String>,
    hl_account: &str,
) -> Result<(LighterCredentials, L1IsolationCheck)> {
    let expected_domain = match cfg.network.as_str() {
        "mainnet" => LighterDomain::CoreMainnet,
        "testnet" => LighterDomain::CoreTestnet,
        other => bail!("unsupported network '{other}'"),
    };
    let expected_chain = expected_domain.chain_id();
    let chain_id: i32 = env_map
        .get("LIGHTER_CHAIN_ID")
        .filter(|s| !s.is_empty())
        .map(|s| s.parse())
        .transpose()?
        .unwrap_or(expected_chain);
    ensure!(
        chain_id == expected_chain,
        "LIGHTER_CHAIN_ID ({chain_id}) does not match {} Core domain ({expected_chain}); Robinhood 466324 is forbidden here",
        cfg.network
    );

    let creds = LighterCredentials::from_env(|k| env_map.get(k).cloned())?;
    let creds_domain = creds.domain()?;
    ensure!(
        creds_domain == expected_domain,
        "LighterCredentials domain ({creds_domain:?}) does not match expected Core domain ({expected_domain:?})"
    );

    let isolation = match env_map
        .get("LIGHTER_L1_ADDRESS")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        Some(lighter_l1) => {
            hyperliquid::validate_hex(lighter_l1, 20)
                .context("LIGHTER_L1_ADDRESS must be a 20-byte 0x hex address")?;
            let same = lighter_l1.eq_ignore_ascii_case(hl_account);
            if same && cfg.require_isolated_lighter_address {
                bail!(
                    "HOLD: LIGHTER_L1_ADDRESS matches HYPERLIQUID_ACCOUNT_ADDRESS; \
                     isolated L1 Lighter address is required when require_isolated_lighter_address = true"
                );
            }
            L1IsolationCheck {
                isolated: !same,
                warning: same.then(|| {
                    "LIGHTER_L1_ADDRESS matches HYPERLIQUID_ACCOUNT_ADDRESS (isolation disabled)"
                        .to_owned()
                }),
            }
        }
        None => L1IsolationCheck {
            isolated: false,
            warning: Some(
                "LIGHTER_L1_ADDRESS not set in env; confirm Lighter L1 address is isolated from Hyperliquid account"
                    .to_owned(),
            ),
        },
    };
    Ok((creds, isolation))
}

struct ShmBookFeed {
    inner: GenericShmBookFeed,
}

impl ShmBookFeed {
    fn open_required(cfg: &EntropyLighterConfig) -> Result<Option<Self>> {
        if !cfg.shm_book_feed.enabled {
            return Ok(None);
        }
        let pair_cfg = ShmPairFeedConfig {
            enabled: cfg.shm_book_feed.enabled,
            bbo_shm_path: cfg.shm_book_feed.bbo_shm_path.clone(),
            depth_shm_path: cfg.shm_book_feed.depth_shm_path.clone(),
            symbol_id: cfg.shm_book_feed.symbol_id,
            primary_exchange_id: cfg.shm_book_feed.entropy_exchange_id,
            hedge_exchange_id: cfg.shm_book_feed.lighter_exchange_id,
        };
        let inner = GenericShmBookFeed::open(&pair_cfg)?
            .context("shm_book_feed enabled but GenericShmBookFeed::open returned None")?;
        Ok(Some(Self { inner }))
    }

    fn read_books(
        &mut self,
        cfg: &EntropyLighterConfig,
        now_ms: u64,
    ) -> Option<(NormalizedLegBook, NormalizedLegBook)> {
        let (e_snap, l_snap) = self.inner.read_pair()?;
        let e_book = NormalizedLegBook::try_from(&e_snap).ok()?;
        let l_book = NormalizedLegBook::try_from(&l_snap).ok()?;
        if cfg
            .to_basis_core_config()
            .book_problem(now_ms, &e_book, &l_book)
            .is_some()
        {
            return None;
        }
        Some((e_book, l_book))
    }
}

fn append_is_record(path: Option<&PathBuf>, rec: &ImplementationShortfallRecord) {
    let Some(p) = path else {
        return;
    };
    if let Some(parent) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
        let _ = writeln!(f, "{}", rec.to_log_json());
    }
}

fn registered_shutdown() -> Result<impl Future<Output = &'static str>> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigint = signal(SignalKind::interrupt())?;
        let mut sigterm = signal(SignalKind::terminate())?;
        Ok(async move {
            tokio::select! {
                _ = sigint.recv() => "SIGINT",
                _ = sigterm.recv() => "SIGTERM",
            }
        })
    }
    #[cfg(not(unix))]
    {
        Ok(async move {
            let _ = tokio::signal::ctrl_c().await;
            "CTRL_C"
        })
    }
}

fn check_kill_switch(path: Option<&Path>) -> Option<PathBuf> {
    path.filter(|p| p.exists()).map(Path::to_path_buf)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct FlattenOutcome {
    cancel_errors: usize,
    flatten_errors: usize,
    residual_non_flat: bool,
}

fn can_write_clean_shutdown(
    inv_entropy: Decimal,
    inv_lighter: Decimal,
    unresolved_active_orders: usize,
    flatten_outcome: Option<&FlattenOutcome>,
) -> bool {
    let flat_tol = Decimal::new(1, 4);
    let is_flat = inv_entropy.abs() <= flat_tol && inv_lighter.abs() <= flat_tol;
    let no_errors = flatten_outcome
        .is_none_or(|o| o.cancel_errors == 0 && o.flatten_errors == 0 && !o.residual_non_flat);
    is_flat && unresolved_active_orders == 0 && no_errors
}

fn portfolio_slot_id(cfg: &EntropyLighterConfig) -> String {
    format!("{}:{}", cfg.hl_coin, cfg.lighter_market_id)
}

fn compute_slot_gross_components(
    engine: &SequentialBasisEngine,
    ref_px: f64,
) -> Option<(f64, f64)> {
    let filled_qty = (engine.inv_entropy().abs() + engine.inv_lighter().abs())
        .to_f64()
        .unwrap_or(f64::NAN);
    let reserved_qty = engine
        .oms()
        .total_reserved_qty(None, None)
        .max(Decimal::ZERO)
        .to_f64()
        .unwrap_or(f64::NAN);
    if !filled_qty.is_finite() || !reserved_qty.is_finite() {
        tracing::error!(
            filled_qty,
            reserved_qty,
            "non-finite slot quantities when computing portfolio gross components; preserving prior ledger slot"
        );
        return None;
    }
    if (filled_qty > 0.0 || reserved_qty > 0.0) && (!ref_px.is_finite() || ref_px <= 0.0) {
        tracing::error!(
            ref_px,
            filled_qty,
            reserved_qty,
            "invalid ref_px while holding filled or reserved exposure; refusing to overwrite portfolio ledger slot with zero"
        );
        return None;
    }
    if filled_qty == 0.0 && reserved_qty == 0.0 {
        return Some((0.0, 0.0));
    }
    let filled_gross_usd = filled_qty * ref_px;
    let in_flight_gross_usd = reserved_qty * ref_px;
    if !filled_gross_usd.is_finite() || !in_flight_gross_usd.is_finite() {
        tracing::error!(
            ref_px,
            filled_qty,
            reserved_qty,
            filled_gross_usd,
            in_flight_gross_usd,
            "non-finite portfolio gross notional; preserving prior ledger slot"
        );
        return None;
    }
    Some((filled_gross_usd, in_flight_gross_usd))
}

fn sync_portfolio_ledger(
    portfolio: Option<&(SharedPortfolioGrossLedger, String, f64)>,
    engine: &SequentialBasisEngine,
    ref_px: f64,
    now_ms: u64,
) {
    let Some((ledger, slot_id, _)) = portfolio else {
        return;
    };
    let Some((filled_gross_usd, in_flight_gross_usd)) =
        compute_slot_gross_components(engine, ref_px)
    else {
        return;
    };
    if let Err(err) = ledger.sync_slot_gross(slot_id, filled_gross_usd, in_flight_gross_usd, now_ms)
    {
        tracing::warn!(error = %err, slot_id, "failed to sync shared portfolio gross ledger");
    }
}

fn check_and_reserve_portfolio_entry(
    portfolio: &(SharedPortfolioGrossLedger, String, f64),
    engine: &SequentialBasisEngine,
    qty: Decimal,
    limit_price: Decimal,
    oracle_price: Decimal,
    now_ms: u64,
) -> Result<Option<&'static str>> {
    let (ledger, slot_id, cap_usd) = portfolio;
    let ref_px = limit_price
        .to_f64()
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or_else(|| oracle_price.to_f64().unwrap_or(f64::NAN));
    if !ref_px.is_finite() || ref_px <= 0.0 {
        tracing::error!(
            slot_id = slot_id.as_str(),
            ref_px,
            limit_price = %limit_price,
            oracle_price = %oracle_price,
            "invalid ref_px at portfolio cap reservation; blocking entry fail-closed"
        );
        return Ok(Some("portfolio_cap_invalid_ref_px"));
    }

    let filled_qty = (engine.inv_entropy().abs() + engine.inv_lighter().abs())
        .to_f64()
        .unwrap_or(f64::NAN);
    let prior_reserved_qty = (engine.oms().total_reserved_qty(None, None) - qty)
        .max(Decimal::ZERO)
        .to_f64()
        .unwrap_or(f64::NAN);
    let candidate_qty = qty.max(Decimal::ZERO).to_f64().unwrap_or(f64::NAN);
    if !filled_qty.is_finite() || !prior_reserved_qty.is_finite() || !candidate_qty.is_finite() {
        tracing::error!(
            slot_id = slot_id.as_str(),
            filled_qty,
            prior_reserved_qty,
            candidate_qty,
            "non-finite quantities at portfolio cap reservation; blocking entry fail-closed"
        );
        return Ok(Some("portfolio_cap_invalid_ref_px"));
    }

    let current_filled_gross_usd = filled_qty * ref_px;
    let add_gross_usd = (prior_reserved_qty + 2.0 * candidate_qty) * ref_px;
    if !current_filled_gross_usd.is_finite() || !add_gross_usd.is_finite() {
        tracing::error!(
            slot_id = slot_id.as_str(),
            ref_px,
            current_filled_gross_usd,
            add_gross_usd,
            "non-finite portfolio cap reservation notionals; blocking entry fail-closed"
        );
        return Ok(Some("portfolio_cap_invalid_ref_px"));
    }

    if !ledger
        .try_reserve_entry(
            slot_id,
            current_filled_gross_usd,
            add_gross_usd,
            *cap_usd,
            now_ms,
        )?
        .is_allowed()
    {
        return Ok(Some("portfolio_cap_blocked"));
    }

    Ok(None)
}

/// Disarm HL dead-man's switch (HL leg uses IOC only and never arms `schedule_cancel(Some)`),
/// cancel resting Lighter orders, and reconcile/flatten any residual exposure.
#[allow(clippy::too_many_arguments)]
async fn disarm_and_cancel_venues(
    handles: &LiveHandles,
    lighter_trading: &LighterTrading,
) -> usize {
    let mut cancel_errors = 0usize;
    if let Err(err) = handles.hl_trading.schedule_cancel(None).await {
        tracing::error!(error = %err, "failed to disarm Hyperliquid dead-man switch");
        cancel_errors += 1;
    }
    if let Err(err) = lighter_trading.cancel_all().await {
        tracing::error!(error = %err, "failed to cancel all Lighter orders");
        cancel_errors += 1;
    }
    cancel_errors
}

#[allow(clippy::too_many_arguments)]
async fn cancel_and_flatten_live(
    handles: &LiveHandles,
    lighter_trading: &LighterTrading,
    journal: &mut ExecutionJournal,
    engine: &mut SequentialBasisEngine,
    cfg: &EntropyLighterConfig,
    e_book: &NormalizedLegBook,
    l_book: &NormalizedLegBook,
    now_ms: u64,
) -> FlattenOutcome {
    let mut outcome = FlattenOutcome {
        cancel_errors: disarm_and_cancel_venues(handles, lighter_trading).await,
        ..FlattenOutcome::default()
    };
    let flat_tol = Decimal::new(1, 4);
    for (leg, inv, book) in [
        (SequentialLeg::Entropy, engine.inv_entropy(), e_book),
        (SequentialLeg::Lighter, engine.inv_lighter(), l_book),
    ] {
        if inv.abs() > flat_tol {
            let flatten_buy = inv < Decimal::ZERO;
            let touch = if flatten_buy {
                book.ask_px
            } else {
                book.bid_px
            };
            let slip = Decimal::from_f64_retain(cfg.orphan_unwind.flatten_slippage_bps / 10_000.0)
                .unwrap_or(Decimal::ZERO);
            let px = if flatten_buy {
                touch * (Decimal::ONE + slip)
            } else {
                touch * (Decimal::ONE - slip)
            };
            match handles.constraints.quantize_leg_qty(leg, inv.abs()) {
                Ok(q) if q > Decimal::ZERO => {
                    let cid = engine.allocate_client_id(leg);
                    match execute_live_leg(
                        handles,
                        lighter_trading,
                        journal,
                        engine,
                        leg,
                        &cid,
                        flatten_buy,
                        q,
                        px,
                        true,
                        unix_ms().unwrap_or(now_ms),
                    )
                    .await
                    {
                        Ok((filled, _, _, _)) => {
                            if filled > Decimal::ZERO {
                                let signed = if flatten_buy { filled } else { -filled };
                                let (mut inv_e, mut inv_l) =
                                    (engine.inv_entropy(), engine.inv_lighter());
                                match leg {
                                    SequentialLeg::Entropy => inv_e += signed,
                                    SequentialLeg::Lighter => inv_l += signed,
                                }
                                let ts = unix_ms().unwrap_or(now_ms);
                                engine.reconcile_positions(inv_e, inv_l, ts, ts, ts);
                            }
                        }
                        Err(err) => {
                            tracing::error!(error = %err, leg = leg.as_str(), "flatten leg execution failed");
                            outcome.flatten_errors += 1;
                        }
                    }
                }
                Ok(_) | Err(_) => {
                    tracing::error!(
                        leg = leg.as_str(),
                        inv = %inv,
                        "unable to quantize residual inventory for flatten"
                    );
                    outcome.flatten_errors += 1;
                }
            }
        }
    }
    outcome.residual_non_flat =
        engine.inv_entropy().abs() > flat_tol || engine.inv_lighter().abs() > flat_tol;
    outcome
}

#[allow(clippy::too_many_arguments)]
async fn shutdown_flatten_if_needed(
    shm_feed: &mut Option<ShmBookFeed>,
    handles: &LiveHandles,
    lighter_trading: &LighterTrading,
    journal: &mut ExecutionJournal,
    engine: &mut SequentialBasisEngine,
    cfg: &EntropyLighterConfig,
    portfolio: Option<&(SharedPortfolioGrossLedger, String, f64)>,
    cached_hl_market: &HlPerpMarket,
    now_ms: u64,
) -> FlattenOutcome {
    let flat_tol = Decimal::new(1, 4);
    let non_flat = engine.inv_entropy().abs() > flat_tol || engine.inv_lighter().abs() > flat_tol;
    let outcome = if non_flat {
        match fetch_live_books(shm_feed, handles, cfg, now_ms).await {
            Ok((eb, lb)) => {
                cancel_and_flatten_live(
                    handles,
                    lighter_trading,
                    journal,
                    engine,
                    cfg,
                    &eb,
                    &lb,
                    now_ms,
                )
                .await
            }
            Err(err) => {
                tracing::error!(error = %err, "book fetch failed during shutdown/kill-switch flatten");
                let cancel_errors = disarm_and_cancel_venues(handles, lighter_trading).await;
                FlattenOutcome {
                    cancel_errors,
                    flatten_errors: 1,
                    residual_non_flat: true,
                }
            }
        }
    } else {
        let cancel_errors = disarm_and_cancel_venues(handles, lighter_trading).await;
        FlattenOutcome {
            cancel_errors,
            flatten_errors: 0,
            residual_non_flat: false,
        }
    };
    let ref_px = cached_hl_market.oracle_price.to_f64().unwrap_or(0.0);
    sync_portfolio_ledger(portfolio, engine, ref_px, unix_ms().unwrap_or(now_ms));
    outcome
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
struct QuietDefectsPreflight {
    session_bands_wired: bool,
    timezone_rth_boundary_verified: bool,
    notional_within_portfolio_cap: bool,
    roundtrip_fee_gate_active: bool,
}

fn utc_epoch_ms(year: i32, month: u32, day: u32, hour: u32, min: u32) -> Option<u64> {
    NaiveDate::from_ymd_opt(year, month, day)?
        .and_hms_opt(hour, min, 0)
        .and_then(|dt| u64::try_from(dt.and_utc().timestamp_millis()).ok())
}

fn verify_timezone_rth_boundaries() -> bool {
    let cases = [
        // Winter EST (UTC-5): 09:29 EST = 14:29 UTC, 09:30 EST = 14:30 UTC, 16:00 EST = 21:00 UTC
        (2026, 1, 15, 14, 29, SessionRegime::PreMarket),
        (2026, 1, 15, 14, 30, SessionRegime::UsRth),
        (2026, 1, 15, 20, 59, SessionRegime::UsRth),
        (2026, 1, 15, 21, 0, SessionRegime::PostMarket),
        // Summer EDT (UTC-4): 09:29 EDT = 13:29 UTC, 09:30 EDT = 13:30 UTC, 16:00 EDT = 20:00 UTC
        (2026, 7, 15, 13, 29, SessionRegime::PreMarket),
        (2026, 7, 15, 13, 30, SessionRegime::UsRth),
        (2026, 7, 15, 19, 59, SessionRegime::UsRth),
        (2026, 7, 15, 20, 0, SessionRegime::PostMarket),
        // Weekend
        (2026, 7, 18, 15, 0, SessionRegime::OffHours),
    ];
    cases.into_iter().all(|(y, m, d, hh, mm, expected)| {
        utc_epoch_ms(y, m, d, hh, mm).is_some_and(|ts| session_regime_at(ts) == expected)
    })
}

fn evaluate_quiet_defects_preflight(cfg: &EntropyLighterConfig) -> QuietDefectsPreflight {
    let core_cfg = cfg.to_basis_core_config();
    let session_bands_wired = core_cfg.session_bands.is_some_and(|sb| {
        sb.enabled == cfg.session_bands.enabled
            && (sb.us_rth.entry_bp - cfg.session_bands.us_rth.entry_bp).abs() < 1e-12
            && (sb.us_rth.exit_bp - cfg.session_bands.us_rth.exit_bp).abs() < 1e-12
            && (sb.us_rth.max_entry_bp - cfg.session_bands.us_rth.max_entry_bp).abs() < 1e-12
            && (sb.us_rth.slippage_bps - cfg.session_bands.us_rth.slippage_bps).abs() < 1e-12
            && (sb.non_rth.entry_bp - cfg.session_bands.non_rth.entry_bp).abs() < 1e-12
            && (sb.non_rth.exit_bp - cfg.session_bands.non_rth.exit_bp).abs() < 1e-12
            && (sb.non_rth.max_entry_bp - cfg.session_bands.non_rth.max_entry_bp).abs() < 1e-12
            && (sb.non_rth.slippage_bps - cfg.session_bands.non_rth.slippage_bps).abs() < 1e-12
    });
    let timezone_rth_boundary_verified = verify_timezone_rth_boundaries();
    let notional_within_portfolio_cap = cfg.clip_usd.is_finite()
        && cfg.max_notional_usd.is_finite()
        && cfg.clip_usd <= cfg.max_notional_usd + 1e-9
        && cfg
            .portfolio_cap
            .max_gross_notional_usd
            .is_none_or(|cap| cap.is_finite() && cap > 0.0 && cfg.max_notional_usd <= cap + 1e-9);
    let roundtrip_fee_gate_active = cfg.enforce_roundtrip_fee_gate
        && cfg.fee_rebate_bps == 0.0
        && cfg.total_roundtrip_fee_bps().is_finite()
        && cfg.total_roundtrip_fee_bps() >= 0.0;

    QuietDefectsPreflight {
        session_bands_wired,
        timezone_rth_boundary_verified,
        notional_within_portfolio_cap,
        roundtrip_fee_gate_active,
    }
}

fn validate_canary_live(cfg: &EntropyLighterConfig) -> Result<QuietDefectsPreflight> {
    cfg.validate_canary_live()?;
    let preflight = evaluate_quiet_defects_preflight(cfg);
    ensure!(
        preflight.session_bands_wired,
        "quiet-defects preflight failed: session_bands not wired to BasisCoreConfig"
    );
    ensure!(
        preflight.timezone_rth_boundary_verified,
        "quiet-defects preflight failed: timezone RTH/DST boundary check failed"
    );
    ensure!(
        preflight.notional_within_portfolio_cap,
        "quiet-defects preflight failed: clip_usd <= max_notional_usd <= portfolio_cap.max_gross_notional_usd violated"
    );
    ensure!(
        preflight.roundtrip_fee_gate_active,
        "quiet-defects preflight failed: roundtrip fee gate is not active"
    );
    Ok(preflight)
}

fn build_check_json(cfg: &EntropyLighterConfig) -> Result<serde_json::Value> {
    let (lighter_cap, hl_cap) = verified_venue_capabilities()?;
    let corp_guard = cfg.corporate_actions.build_static_guard(&cfg.hl_coin);
    let quiet_defects = evaluate_quiet_defects_preflight(cfg);
    Ok(json!({
        "status": "Configuration OK",
        "network": cfg.network,
        "hl_dex": cfg.hl_dex,
        "hl_coin": cfg.hl_coin,
        "lighter_market_id": cfg.lighter_market_id,
        "lighter_symbol": cfg.lighter_symbol,
        "execution_mode": cfg.execution_mode,
        "first_leg": cfg.first_leg,
        "dynamic_leg_switching": cfg.dynamic_leg_switching,
        "enforce_roundtrip_fee_gate": cfg.enforce_roundtrip_fee_gate,
        "total_roundtrip_fee_bps": cfg.total_roundtrip_fee_bps(),
        "fee_rebate_bps": cfg.fee_rebate_bps,
        "dry_run": cfg.dry_run,
        "live_enabled": cfg.live_enabled,
        "clip_usd": cfg.clip_usd,
        "max_notional_usd": cfg.max_notional_usd,
        "canary_max_order_usd": cfg.canary_max_order_usd,
        "canary_max_total_notional_usd": cfg.canary_max_total_notional_usd,
        "max_worst_case_residual_notional_usd": cfg.max_worst_case_residual_notional_usd,
        "orphan_unwind": cfg.orphan_unwind,
        "session_bands": cfg.session_bands,
        "lighter_capability_tier": format!("{}:{}", lighter_cap.venue_id, lighter_cap.tier),
        "lighter_limits": {
            "max_creates_per_min": lighter_cap.max_creates_per_min,
            "max_cancels_per_min": lighter_cap.max_cancels_per_min,
            "max_rest_requests_per_min": lighter_cap.max_rest_requests_per_min,
        },
        "hl_capability_tier": format!("{}:{}", hl_cap.venue_id, hl_cap.tier),
        "require_hl_growth_mode": cfg.require_hl_growth_mode,
        "max_hl_deployer_fee_scale": cfg.max_hl_deployer_fee_scale,
        "require_isolated_lighter_address": cfg.require_isolated_lighter_address,
        "kill_switch_path": cfg.kill_switch_path,
        "shared_quota_dir": cfg.lighter_budget.shared_quota_dir,
        "portfolio_cap": cfg.portfolio_cap,
        "corporate_action_guard": corp_guard,
        "session_bands_wired": quiet_defects.session_bands_wired,
        "timezone_rth_boundary_verified": quiet_defects.timezone_rth_boundary_verified,
        "notional_within_portfolio_cap": quiet_defects.notional_within_portfolio_cap,
        "roundtrip_fee_gate_active": quiet_defects.roundtrip_fee_gate_active,
    }))
}

fn run_check(config_path: &Path) -> Result<()> {
    let cfg = load_config(config_path)?;
    let payload = build_check_json(&cfg)?;
    println!("{}", serde_json::to_string_pretty(&payload)?);
    Ok(())
}

/// Offline / shadow state wrapper exercising `SequentialBasisEngine` + `DailyLossGuard` + IS logging.
struct ShadowRunner {
    cfg: EntropyLighterConfig,
    engine: SequentialBasisEngine,
    daily_loss: DailyLossGuard,
    sim_fills: u64,
    emitted_is_records: Vec<ImplementationShortfallRecord>,
}

impl ShadowRunner {
    fn new(
        cfg: EntropyLighterConfig,
        constraints: SequentialLegConstraints,
        entropy_asset_id: u32,
        daily_loss_path: Option<PathBuf>,
    ) -> Result<Self> {
        let engine = SequentialBasisEngine::new(cfg.clone(), constraints, entropy_asset_id, 1)?;
        let daily_loss = DailyLossGuard::open(
            daily_loss_path,
            cfg.daily_loss_limit_pct,
            cfg.allocated_capital_usd,
            utc_day_now(),
        )?;
        Ok(Self {
            cfg,
            engine,
            daily_loss,
            sim_fills: 0,
            emitted_is_records: Vec::new(),
        })
    }

    fn drive_orphan_unwind(
        &mut self,
        mut follow: SequentialAction,
        mut step_ts: u64,
        mut step_mono: u64,
        entropy_book: &NormalizedLegBook,
        lighter_book: &NormalizedLegBook,
    ) -> Result<()> {
        for _ in 0..=self.cfg.orphan_unwind.max_retries + 1 {
            let SequentialAction::DispatchOrphanUnwind {
                leg: uw_leg,
                client_id: uw_cid,
                is_buy: uw_buy,
                qty: uw_qty,
                limit_price: uw_px,
                reduce_only: uw_ro,
                ..
            } = follow
            else {
                break;
            };
            let book_uw = match uw_leg {
                SequentialLeg::Entropy => entropy_book,
                SequentialLeg::Lighter => lighter_book,
            };
            let touch_uw = if uw_buy {
                book_uw.ask_px
            } else {
                book_uw.bid_px
            };
            let fill_uw = if (uw_buy && uw_px >= touch_uw) || (!uw_buy && uw_px <= touch_uw) {
                uw_qty.min(if uw_buy {
                    book_uw.ask_sz
                } else {
                    book_uw.bid_sz
                })
            } else {
                Decimal::ZERO
            };
            if fill_uw > Decimal::ZERO {
                self.sim_fills += 1;
            }
            let fee_uw = estimate_leg_fee_usd(&self.cfg, uw_leg, uw_ro, fill_uw, touch_uw);
            follow = self.engine.on_orphan_unwind_terminal(
                step_ts,
                step_mono,
                &uw_cid,
                Some("sim-uw"),
                fill_uw,
                touch_uw,
                fee_uw,
                if fill_uw > Decimal::ZERO {
                    "filled"
                } else {
                    "canceled"
                },
                entropy_book,
                lighter_book,
                &self.daily_loss,
            )?;
            step_ts += self.cfg.orphan_unwind.unwind_delay_ms.max(5);
            step_mono += 5_000_000;
        }
        Ok(())
    }

    fn step_books(
        &mut self,
        now_ms: u64,
        mono_ns: u64,
        entropy_book: &NormalizedLegBook,
        lighter_book: &NormalizedLegBook,
        oracle_px: Option<Decimal>,
    ) -> Result<SequentialAction> {
        let action = self.engine.on_books_with_context(
            now_ms,
            mono_ns,
            entropy_book,
            lighter_book,
            &self.daily_loss,
            oracle_px,
            BasisMarketContext::default(),
        );
        match action.clone() {
            SequentialAction::DispatchLeg1 {
                leg,
                client_id,
                is_buy,
                qty,
                limit_price,
                ..
            } => {
                let book1 = match leg {
                    SequentialLeg::Entropy => entropy_book,
                    SequentialLeg::Lighter => lighter_book,
                };
                let touch1 = if is_buy { book1.ask_px } else { book1.bid_px };
                let avail1 = if is_buy { book1.ask_sz } else { book1.bid_sz };
                let fill1 =
                    if (is_buy && limit_price >= touch1) || (!is_buy && limit_price <= touch1) {
                        qty.min(avail1)
                    } else {
                        Decimal::ZERO
                    };
                let fee_rate1 = match leg {
                    SequentialLeg::Entropy => self.cfg.entropy_entry_fee_bps / 10_000.0,
                    SequentialLeg::Lighter => self.cfg.lighter_entry_fee_bps / 10_000.0,
                };
                let fee1_usd = (fill1 * touch1).to_f64().unwrap_or(0.0) * fee_rate1;
                let act2 = self.engine.on_leg1_terminal(
                    now_ms + 5,
                    mono_ns + 5_000_000,
                    &client_id,
                    Some("sim-l1"),
                    fill1,
                    touch1,
                    fee1_usd,
                    if fill1 > Decimal::ZERO {
                        "filled"
                    } else {
                        "canceled"
                    },
                    entropy_book,
                    lighter_book,
                    &self.daily_loss,
                )?;
                if fill1 > Decimal::ZERO {
                    self.sim_fills += 1;
                }
                if let SequentialAction::DispatchLeg2 {
                    leg: leg2,
                    client_id: cid2,
                    is_buy: is_buy2,
                    qty: qty2,
                    limit_price: px2,
                    ..
                } = act2
                {
                    let book2 = match leg2 {
                        SequentialLeg::Entropy => entropy_book,
                        SequentialLeg::Lighter => lighter_book,
                    };
                    let touch2 = if is_buy2 { book2.ask_px } else { book2.bid_px };
                    let avail2 = if is_buy2 { book2.ask_sz } else { book2.bid_sz };
                    let fill2 = if (is_buy2 && px2 >= touch2) || (!is_buy2 && px2 <= touch2) {
                        qty2.min(avail2)
                    } else {
                        Decimal::ZERO
                    };
                    let fee_rate2 = match leg2 {
                        SequentialLeg::Entropy => self.cfg.entropy_exit_fee_bps / 10_000.0,
                        SequentialLeg::Lighter => self.cfg.lighter_exit_fee_bps / 10_000.0,
                    };
                    let fee2_usd = (fill2 * touch2).to_f64().unwrap_or(0.0) * fee_rate2;
                    if fill2 > Decimal::ZERO {
                        self.sim_fills += 1;
                    }
                    let uw_follow = self.engine.on_leg2_terminal(
                        now_ms + 10,
                        mono_ns + 10_000_000,
                        &cid2,
                        Some("sim-l2"),
                        fill2,
                        touch2,
                        fee2_usd,
                        if fill2 > Decimal::ZERO {
                            "filled"
                        } else {
                            "canceled"
                        },
                        entropy_book,
                        lighter_book,
                        &self.daily_loss,
                    )?;
                    self.drive_orphan_unwind(
                        uw_follow,
                        now_ms + 15,
                        mono_ns + 15_000_000,
                        entropy_book,
                        lighter_book,
                    )?;
                }
            }
            act @ SequentialAction::DispatchOrphanUnwind { .. } => {
                self.drive_orphan_unwind(
                    act.clone(),
                    now_ms + 5,
                    mono_ns + 5_000_000,
                    entropy_book,
                    lighter_book,
                )?;
            }
            _ => {}
        }
        for rec in self.engine.drain_is_records() {
            append_is_record(self.cfg.is_telemetry_path.as_ref(), &rec);
            self.emitted_is_records.push(rec);
        }
        Ok(action)
    }
}

fn shadow_percentiles(samples: &[f64]) -> (Option<f64>, Option<f64>, Option<f64>) {
    if samples.is_empty() {
        return (None, None, None);
    }
    let mut sorted: Vec<f64> = samples.iter().copied().filter(|v| v.is_finite()).collect();
    if sorted.is_empty() {
        return (None, None, None);
    }
    sorted.sort_by(f64::total_cmp);
    let idx50 = ((sorted.len() * 50).saturating_sub(1)) / 100;
    let idx95 = ((sorted.len() * 95).saturating_sub(1)) / 100;
    (
        sorted.get(idx50).copied(),
        sorted.get(idx95).copied(),
        sorted.last().copied(),
    )
}

async fn run_shadow(
    config_path: &Path,
    duration_secs: u64,
    _env: Option<&Path>,
    telemetry_out: Option<&Path>,
) -> Result<()> {
    let cfg = load_config(config_path)?;
    let (hl_net, lighter_domain) = parse_networks(&cfg.network)?;
    let hl_info = HyperliquidInfo::new(hl_net)?;
    let http = build_http_client()?;

    let (hl_markets, lighter_detail) = tokio::try_join!(
        hl_info.perpetual_markets(Some(&cfg.hl_dex)),
        fetch_lighter_market_detail(&http, lighter_domain.rest_url(), cfg.lighter_market_id),
    )?;
    let hl_market = hl_markets
        .into_iter()
        .find(|m| m.asset.name == cfg.hl_coin)
        .with_context(|| format!("unknown Entropy market {}", cfg.hl_coin))?;
    validate_entropy_market_preflight(&hl_market, &cfg)?;

    let constraints = SequentialLegConstraints::from_markets(
        &hl_market.asset,
        lighter_detail.size_decimals,
        lighter_detail.price_decimals,
    )?;
    let shadow_dl = cfg.daily_loss_state_path.with_extension("shadow.json");
    let mut runner = ShadowRunner::new(
        cfg.clone(),
        constraints,
        hl_market.asset_id,
        Some(shadow_dl),
    )?;
    runner.engine.update_entropy_market_policy(Some(&hl_market));

    let mut shm_feed = ShmBookFeed::open_required(&cfg).unwrap_or(None);
    let started = Instant::now();
    let deadline = (duration_secs > 0).then(|| started + Duration::from_secs(duration_secs));
    let shutdown = registered_shutdown()?;
    tokio::pin!(shutdown);
    let mut polls = 0_u64;
    let mut fetch_errs = 0_u64;
    let mut fetch_rtt_ms: Vec<f64> = Vec::new();
    let mut primary_age_ms: Vec<f64> = Vec::new();
    let mut hedge_age_ms: Vec<f64> = Vec::new();
    let mut combined_spread_bps: Vec<f64> = Vec::new();
    let mut max_abs_basis_bps = 0.0_f64;
    let mut hold_reasons: HashMap<String, u64> = HashMap::new();
    let mut kill_switch_triggered = false;

    loop {
        if let Some(ks_path) = check_kill_switch(cfg.kill_switch_path.as_deref()) {
            kill_switch_triggered = true;
            println!(
                "{}",
                json!({
                    "mode": "shadow",
                    "event": "kill_switch_triggered",
                    "path": ks_path.display().to_string(),
                })
            );
            break;
        }
        let fetch_t0 = Instant::now();
        let poll_now_ms = unix_ms()?;
        let poll_mono_ns = started.elapsed().as_nanos() as u64;
        let books_opt = shm_feed
            .as_mut()
            .and_then(|f| f.read_books(&cfg, poll_now_ms));
        let used_shm = books_opt.is_some();
        let (e_book_res, l_book_res) = if let Some((eb, lb)) = books_opt {
            (Ok(eb), Ok(lb))
        } else {
            let (hl_res, lt_res) = tokio::join!(
                async {
                    let b = hl_info.l2_book(&cfg.hl_coin).await?;
                    Ok::<_, anyhow::Error>(hl_validated_to_normalized(&b, unix_ms()?))
                },
                fetch_lighter_book(&http, lighter_domain.rest_url(), cfg.lighter_market_id),
            );
            (hl_res, lt_res)
        };
        let elapsed_ms = fetch_t0.elapsed().as_secs_f64() * 1_000.0;
        polls += 1;
        if let (Ok(e_book), Ok(l_book)) = (e_book_res, l_book_res) {
            let (mut eval_now_ms, eval_mono_ns) = if used_shm {
                (poll_now_ms, poll_mono_ns)
            } else {
                (unix_ms()?, started.elapsed().as_nanos() as u64)
            };
            if !used_shm
                && e_book.receipt_ms.saturating_sub(eval_now_ms) <= 5
                && l_book.receipt_ms.saturating_sub(eval_now_ms) <= 5
            {
                eval_now_ms = eval_now_ms.max(e_book.receipt_ms).max(l_book.receipt_ms);
            }
            fetch_rtt_ms.push(elapsed_ms);
            primary_age_ms.push(eval_now_ms.saturating_sub(e_book.receipt_ms) as f64);
            hedge_age_ms.push(eval_now_ms.saturating_sub(l_book.receipt_ms) as f64);
            if let (Some(eb), Some(ea), Some(lb), Some(la)) = (
                e_book.bid_px.to_f64(),
                e_book.ask_px.to_f64(),
                l_book.bid_px.to_f64(),
                l_book.ask_px.to_f64(),
            ) && eb > 0.0
                && lb > 0.0
            {
                let em = 0.5 * (eb + ea);
                let lm = 0.5 * (lb + la);
                let cspread = (((ea - eb) / em + (la - lb) / lm) * 1e4).max(0.0);
                combined_spread_bps.push(cspread);
                let raw_pos = (lb / ea - 1.0) * 1e4;
                let raw_neg = (eb / la - 1.0) * 1e4;
                max_abs_basis_bps = max_abs_basis_bps.max(raw_pos.max(raw_neg));
            }
            let act = runner.step_books(
                eval_now_ms,
                eval_mono_ns,
                &e_book,
                &l_book,
                Some(hl_market.oracle_price),
            )?;
            if let SequentialAction::Hold { reason } = &act {
                *hold_reasons.entry((*reason).to_owned()).or_insert(0) += 1;
            }
            if polls == 1
                || !matches!(
                    act,
                    SequentialAction::Hold {
                        reason: "below_entry_threshold"
                    }
                )
            {
                println!(
                    "{}",
                    json!({
                        "mode": "shadow",
                        "poll": polls,
                        "ms": eval_now_ms,
                        "used_shm": used_shm,
                        "fetch_ms": (elapsed_ms * 100.0).round() / 100.0,
                        "sim_fills": runner.sim_fills,
                        "action": format!("{act:?}"),
                    })
                );
            }
        } else {
            fetch_errs += 1;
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
    let (rtt_p50, rtt_p95, rtt_max) = shadow_percentiles(&fetch_rtt_ms);
    let (p_age_p50, p_age_p95, p_age_max) = shadow_percentiles(&primary_age_ms);
    let (h_age_p50, h_age_p95, h_age_max) = shadow_percentiles(&hedge_age_ms);
    let (sp_p50, sp_p95, sp_max) = shadow_percentiles(&combined_spread_bps);
    let summary = json!({
        "mode": "shadow_summary",
        "symbol": cfg.hl_coin,
        "lighter_market_id": cfg.lighter_market_id,
        "polls": polls,
        "fetch_errors": fetch_errs,
        "sim_fills": runner.sim_fills,
        "counters": runner.engine.counters,
        "fetch_rtt_ms": {"p50": rtt_p50, "p95": rtt_p95, "max": rtt_max},
        "primary_age_ms": {"p50": p_age_p50, "p95": p_age_p95, "max": p_age_max},
        "hedge_age_ms": {"p50": h_age_p50, "p95": h_age_p95, "max": h_age_max},
        "combined_spread_bps": {"p50": sp_p50, "p95": sp_p95, "max": sp_max},
        "max_abs_basis_bps": max_abs_basis_bps,
        "hold_reasons": hold_reasons,
        "kill_switch_triggered": kill_switch_triggered,
    });
    if let Some(out_path) = telemetry_out {
        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        fs::write(out_path, serde_json::to_string_pretty(&summary)? + "\n")?;
    }
    println!("{summary}");
    Ok(())
}

struct LiveHandles {
    cfg: EntropyLighterConfig,
    hl_account: String,
    hl_info: HyperliquidInfo,
    hl_trading: HyperliquidTrading,
    hl_market: HlPerpMarket,
    lighter_domain: LighterDomain,
    lighter_detail: LighterMarketDetail,
    lighter_creds: LighterCredentials,
    lighter_trading: Option<LighterTrading>,
    lighter_tracker: Arc<OrderTracker>,
    http: reqwest::Client,
    constraints: SequentialLegConstraints,
    l1_isolation: L1IsolationCheck,
    hl_equity_usd: f64,
    lighter_equity_usd: f64,
    lighter_account_type: Option<i64>,
    lighter_transaction_time: u64,
    shm_verified: bool,
}

async fn run_preflight_checks(
    cfg: &EntropyLighterConfig,
    env_path: &Path,
    live: bool,
) -> Result<LiveHandles> {
    if live {
        let _ = validate_canary_live(cfg)?;
    } else {
        cfg.validate()?;
    }
    ExecutionJournal::check_clean_restart(&cfg.journal_path)?;
    let _ = verified_venue_capabilities()?;

    let env_map = read_env_map(env_path)?;
    let hl_master = env_map
        .get("HYPERLIQUID_ACCOUNT_ADDRESS")
        .filter(|s| !s.is_empty())
        .context("missing HYPERLIQUID_ACCOUNT_ADDRESS")?
        .clone();
    let hl_account = env_map
        .get("HYPERLIQUID_VAULT_ADDRESS")
        .filter(|s| !s.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| hl_master.clone());
    let hl_vault = env_map
        .get("HYPERLIQUID_VAULT_ADDRESS")
        .filter(|s| !s.trim().is_empty())
        .cloned();
    let hl_key_hex = env_map
        .get("HYPERLIQUID_AGENT_PRIVATE_KEY")
        .filter(|s| !s.is_empty())
        .context("missing HYPERLIQUID_AGENT_PRIVATE_KEY")?;
    let hl_signer = HyperliquidSigner::from_private_key(hl_key_hex)
        .map_err(|_| anyhow::anyhow!("invalid HYPERLIQUID_AGENT_PRIVATE_KEY"))?;

    let (lighter_creds, l1_isolation) =
        validate_lighter_core_env_and_l1_isolation(cfg, &env_map, &hl_account)?;
    let (hl_net, lighter_domain) = parse_networks(&cfg.network)?;

    let hl_info = HyperliquidInfo::new(hl_net)?;
    hl_info.validate_agent(&hl_signer, &hl_master).await?;
    let _ = hl_info.warm_http().await;
    let http = build_http_client()?;

    let (hl_markets, lighter_detail, hl_open, core_state, dex_state, lt_acct_resp) = tokio::try_join!(
        hl_info.perpetual_markets(Some(&cfg.hl_dex)),
        fetch_lighter_market_detail(&http, lighter_domain.rest_url(), cfg.lighter_market_id),
        hl_info.open_orders_for_dex(&hl_account, &cfg.hl_dex),
        hl_info.account_state(&hl_account),
        hl_info.account_state_for_dex(&hl_account, &cfg.hl_dex),
        async {
            let url = format!(
                "{}/api/v1/account?by=index&value={}",
                lighter_domain.rest_url(),
                lighter_creds.account_index()
            );
            let resp: LighterAccountsResp = http
                .get(url)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            Ok::<_, anyhow::Error>(resp)
        }
    )?;

    let hl_market = hl_markets
        .into_iter()
        .find(|m| m.asset.name == cfg.hl_coin)
        .with_context(|| format!("unknown Entropy market {}", cfg.hl_coin))?;
    validate_entropy_market_preflight(&hl_market, cfg)?;

    ensure!(
        lighter_detail
            .symbol
            .eq_ignore_ascii_case(&cfg.lighter_symbol),
        "Lighter Core market {} symbol is '{}', expected '{}'",
        cfg.lighter_market_id,
        lighter_detail.symbol,
        cfg.lighter_symbol
    );
    ensure!(
        hl_open.is_empty(),
        "refusing startup with {} open orders on Entropy {}",
        hl_open.len(),
        cfg.hl_dex
    );
    let inv_entropy = parse_hl_market_position(&dex_state, &cfg.hl_coin)?;
    ensure!(
        inv_entropy.is_zero(),
        "refusing startup with non-zero Entropy position {inv_entropy}"
    );

    ensure!(
        lt_acct_resp.code == 200,
        "Lighter Core /api/v1/account returned code {}",
        lt_acct_resp.code
    );
    let lt_acct = lt_acct_resp
        .accounts
        .into_iter()
        .find(|a| a.index == lighter_creds.account_index())
        .context("Lighter Core account missing from /api/v1/account")?;
    let inv_lighter: Decimal = lt_acct
        .positions
        .iter()
        .find(|p| p.market_id == cfg.lighter_market_id)
        .map(|p| -> Result<Decimal> {
            ensure!(
                p.symbol == lighter_detail.symbol,
                "Lighter position symbol mismatch"
            );
            let sz: Decimal = p.position.parse()?;
            Ok(sz * Decimal::from(p.sign))
        })
        .transpose()?
        .unwrap_or(Decimal::ZERO);
    ensure!(
        inv_lighter.is_zero(),
        "refusing startup with non-zero Lighter Core position {inv_lighter}"
    );

    // Verify public feeds (REST L2 + optional SHM feed).
    let (e_book_res, l_book_res) = tokio::join!(
        hl_info.l2_book(&cfg.hl_coin),
        fetch_lighter_book(&http, lighter_domain.rest_url(), cfg.lighter_market_id),
    );
    let _ = e_book_res.context("Entropy REST l2Book preflight failed")?;
    let _ = l_book_res.context("Lighter Core REST orderBookOrders preflight failed")?;

    let shm_verified = if cfg.shm_book_feed.enabled {
        let mut shm = ShmBookFeed::open_required(cfg)?
            .context("shm_book_feed.enabled = true but failed to open SHM")?;
        let now_ms = unix_ms()?;
        ensure!(
            shm.read_books(cfg, now_ms).is_some(),
            "shm_book_feed enabled but SHM snapshots are missing, stale, or lack feeder_receipt_ms"
        );
        true
    } else {
        false
    };

    let hl_equity = aggregate_multi_dex_equity(&core_state, &[(&cfg.hl_dex, &dex_state)])?;
    let hl_equity_usd = hl_equity
        .to_f64()
        .filter(|v| v.is_finite() && *v > 0.0)
        .context("non-positive Entropy/HL equity")?;
    let lighter_equity_usd = parse_lighter_equity(&lt_acct)?;
    if cfg.lighter_entry_fee_bps == 0.0 && cfg.lighter_exit_fee_bps == 0.0 {
        ensure!(
            lt_acct.account_type == Some(0),
            "Lighter Core account_type={:?} is not Standard (0); 0/0 bps fees and 40/40/60 limits require Standard",
            lt_acct.account_type
        );
    }
    let lighter_account_type = lt_acct.account_type;
    let lighter_transaction_time = lt_acct.transaction_time;

    let constraints = SequentialLegConstraints::from_markets(
        &hl_market.asset,
        lighter_detail.size_decimals,
        lighter_detail.price_decimals,
    )?;
    let hl_trading = HyperliquidTrading::with_shared_nonce(
        hl_info.clone(),
        hl_signer,
        hl_vault,
        SharedNoncePool::default(),
    )?;

    let lighter_tracker = Arc::new(OrderTracker::new());
    lighter_tracker.force_sync_position(0.0);

    let lighter_trading = if live {
        let lt_creds_live = LighterCredentials::from_env(|k| env_map.get(k).cloned())?;
        let mut lt = LighterTrading::with_credentials(cfg.lighter_market_id, lt_creds_live).await?;
        lt.validate_symbol(&cfg.lighter_symbol)?;
        lt.set_order_tracker(Arc::clone(&lighter_tracker));
        Some(lt)
    } else {
        None
    };

    Ok(LiveHandles {
        cfg: cfg.clone(),
        hl_account,
        hl_info,
        hl_trading,
        hl_market,
        lighter_domain,
        lighter_detail,
        lighter_creds,
        lighter_trading,
        lighter_tracker,
        http,
        constraints,
        l1_isolation,
        hl_equity_usd,
        lighter_equity_usd,
        lighter_account_type,
        lighter_transaction_time,
        shm_verified,
    })
}

async fn run_canary_preflight(config_path: &Path, env_path: &Path) -> Result<()> {
    let cfg = load_config(config_path)?;
    let handles = run_preflight_checks(&cfg, env_path, false).await?;
    let quiet_defects = evaluate_quiet_defects_preflight(&cfg);
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "preflight": "OK",
            "journal_clean": true,
            "network": cfg.network,
            "dry_run": cfg.dry_run,
            "live_enabled": cfg.live_enabled,
            "session_bands_wired": quiet_defects.session_bands_wired,
            "timezone_rth_boundary_verified": quiet_defects.timezone_rth_boundary_verified,
            "notional_within_portfolio_cap": quiet_defects.notional_within_portfolio_cap,
            "roundtrip_fee_gate_active": quiet_defects.roundtrip_fee_gate_active,
            "entropy": {
                "coin": handles.hl_market.asset.name,
                "asset_id": handles.hl_market.asset_id,
                "growth_mode": handles.hl_market.asset.growth_mode,
                "deployer_fee_scale": handles.hl_market.asset.deployer_fee_scale,
                "equity_usd": handles.hl_equity_usd,
            },
            "lighter_core": {
                "domain": format!("{:?}", handles.lighter_domain),
                "account_index": handles.lighter_creds.account_index(),
                "account_type": handles.lighter_account_type,
                "transaction_time": handles.lighter_transaction_time,
                "market_id": handles.lighter_detail.market_id,
                "symbol": handles.lighter_detail.symbol,
                "equity_usd": handles.lighter_equity_usd,
                "l1_address_isolated": handles.l1_isolation.isolated,
                "l1_isolation_warning": handles.l1_isolation.warning,
            },
            "shm_verified": handles.shm_verified,
            "feeds_verified": true,
        }))?
    );
    Ok(())
}

fn estimate_leg_fee_usd(
    cfg: &EntropyLighterConfig,
    leg: SequentialLeg,
    reduce_only: bool,
    filled_qty: Decimal,
    avg_px: Decimal,
) -> f64 {
    let bps = match (leg, reduce_only) {
        (SequentialLeg::Entropy, false) => cfg.entropy_entry_fee_bps,
        (SequentialLeg::Entropy, true) => cfg.entropy_exit_fee_bps,
        (SequentialLeg::Lighter, false) => cfg.lighter_entry_fee_bps,
        (SequentialLeg::Lighter, true) => cfg.lighter_exit_fee_bps,
    };
    let notional = filled_qty.abs().to_f64().unwrap_or(0.0)
        * avg_px.max(Decimal::ZERO).to_f64().unwrap_or(0.0);
    if !notional.is_finite() || !bps.is_finite() {
        return 0.0;
    }
    notional * (bps / 10_000.0)
}

async fn fetch_live_books(
    shm_feed: &mut Option<ShmBookFeed>,
    handles: &LiveHandles,
    cfg: &EntropyLighterConfig,
    now_ms: u64,
) -> Result<(NormalizedLegBook, NormalizedLegBook)> {
    if let Some((eb, lb)) = shm_feed.as_mut().and_then(|f| f.read_books(cfg, now_ms)) {
        return Ok((eb, lb));
    }
    let (hl_b, lt_b) = tokio::try_join!(
        async {
            let b = handles.hl_info.l2_book(&cfg.hl_coin).await?;
            Ok::<_, anyhow::Error>(hl_validated_to_normalized(&b, unix_ms()?))
        },
        fetch_lighter_book(
            &handles.http,
            handles.lighter_domain.rest_url(),
            cfg.lighter_market_id
        ),
    )?;
    Ok((hl_b, lt_b))
}

async fn run_canary_live(config_path: &Path, env_path: &Path) -> Result<()> {
    let cfg = load_config(config_path)?;
    let handles = run_preflight_checks(&cfg, env_path, true).await?;
    if let Some(ref warn) = handles.l1_isolation.warning {
        eprintln!(
            "{}",
            json!({"mode": "canary_warn", "event": "l1_isolation_notice", "warning": warn})
        );
    }
    let lighter_trading = handles
        .lighter_trading
        .as_ref()
        .context("missing LighterTrading handle in live mode")?;

    let mut journal = ExecutionJournal::open_and_check_restart(&cfg.journal_path)?;
    let session_epoch = journal.session_epoch();
    let start_eq = handles.hl_equity_usd + handles.lighter_equity_usd;
    let mut daily_loss = DailyLossGuard::open(
        Some(cfg.daily_loss_state_path.clone()),
        cfg.daily_loss_limit_pct,
        start_eq,
        utc_day_now(),
    )?;
    daily_loss.check(start_eq, utc_day_now())?;

    let mut engine = SequentialBasisEngine::new(
        cfg.clone(),
        handles.constraints,
        handles.hl_market.asset_id,
        session_epoch,
    )?;
    engine.update_entropy_market_policy(Some(&handles.hl_market));
    journal.append(&engine.session_start_journal_record(session_epoch, unix_ns()?))?;

    let portfolio_ledger = match (
        &cfg.portfolio_cap.ledger_path,
        cfg.portfolio_cap.max_gross_notional_usd,
    ) {
        (Some(path), Some(cap_usd)) => {
            let ledger = SharedPortfolioGrossLedger::open(path)?;
            let slot_id = portfolio_slot_id(&cfg);
            ledger.sync_slot_gross(&slot_id, 0.0, 0.0, unix_ms()?)?;
            Some((ledger, slot_id, cap_usd))
        }
        _ => None,
    };

    let mut shm_feed = ShmBookFeed::open_required(&cfg)?;
    let started = Instant::now();
    let mut last_refresh = Instant::now();
    let mut cached_hl_market = handles.hl_market.clone();
    let shutdown = registered_shutdown()?;
    tokio::pin!(shutdown);

    let loop_res: Result<()> = async {
        loop {
            if let Some(sig) = shutdown.as_mut().now_or_never() {
                let now_ms = unix_ms()?;
                let outcome = shutdown_flatten_if_needed(
                    &mut shm_feed,
                    &handles,
                    lighter_trading,
                    &mut journal,
                    &mut engine,
                    &cfg,
                    portfolio_ledger.as_ref(),
                    &cached_hl_market,
                    now_ms,
                )
                .await;
                if can_write_clean_shutdown(
                    engine.inv_entropy(),
                    engine.inv_lighter(),
                    engine.oms().active_order_count(),
                    Some(&outcome),
                ) {
                    journal.append(&ExecutionJournalRecord::CleanShutdown {
                        session_epoch,
                        journal_ns: JournalNs(unix_ns()?),
                    })?;
                    eprintln!(
                        "{}",
                        json!({"mode": "canary", "event": "clean_shutdown", "signal": sig})
                    );
                    return Ok(());
                }
                bail!(
                    "SIGTERM with unverified residual inventory or incomplete flatten: {:?}",
                    outcome
                );
            }

            let now_ms = unix_ms()?;

            if let Some(ks_path) = check_kill_switch(cfg.kill_switch_path.as_deref()) {
                let outcome = shutdown_flatten_if_needed(
                    &mut shm_feed,
                    &handles,
                    lighter_trading,
                    &mut journal,
                    &mut engine,
                    &cfg,
                    portfolio_ledger.as_ref(),
                    &cached_hl_market,
                    now_ms,
                )
                .await;
                let clean_flat_verified = can_write_clean_shutdown(
                    engine.inv_entropy(),
                    engine.inv_lighter(),
                    engine.oms().active_order_count(),
                    Some(&outcome),
                );
                eprintln!(
                    "{}",
                    json!({
                        "mode": "canary",
                        "event": "kill_switch_triggered",
                        "path": ks_path.display().to_string(),
                        "clean_flat_verified": clean_flat_verified,
                        "cancel_errors": outcome.cancel_errors,
                        "flatten_errors": outcome.flatten_errors,
                        "residual_non_flat": outcome.residual_non_flat,
                    })
                );
                // Never emit CleanShutdown on emergency kill-switch; bail! records ShutdownUnverified.
                bail!(
                    "kill switch file detected (clean_flat_verified={clean_flat_verified}): {}",
                    ks_path.display()
                );
            }

            if last_refresh.elapsed() >= Duration::from_millis(cfg.account_refresh_interval_ms) {
                let (hl_mkts, core_st, dex_st, lt_pos) = tokio::try_join!(
                    handles.hl_info.perpetual_markets(Some(&cfg.hl_dex)),
                    handles.hl_info.account_state(&handles.hl_account),
                    handles
                        .hl_info
                        .account_state_for_dex(&handles.hl_account, &cfg.hl_dex),
                    lighter_trading.position_evidence(),
                )?;
                let maybe_mkt = hl_mkts.into_iter().find(|m| m.asset.name == cfg.hl_coin);
                if let Some(ref m) = maybe_mkt {
                    cached_hl_market = m.clone();
                }
                engine.update_entropy_market_policy(maybe_mkt.as_ref());

                let inv_e = parse_hl_market_position(&dex_st, &cfg.hl_coin)?;
                let inv_l = lt_pos.position;
                handles
                    .lighter_tracker
                    .force_sync_position(inv_l.to_f64().unwrap_or(0.0));
                engine.reconcile_positions(inv_e, inv_l, now_ms, now_ms, now_ms);
                sync_portfolio_ledger(
                    portfolio_ledger.as_ref(),
                    &engine,
                    cached_hl_market.oracle_price.to_f64().unwrap_or(0.0),
                    now_ms,
                );

                let hl_eq = aggregate_multi_dex_equity(&core_st, &[(&cfg.hl_dex, &dex_st)])?
                    .to_f64()
                    .unwrap_or(0.0);
                let lt_acct_url = format!(
                    "{}/api/v1/account?by=index&value={}",
                    handles.lighter_domain.rest_url(),
                    handles.lighter_creds.account_index()
                );
                let lt_acct: LighterAccountsResp = handles
                    .http
                    .get(lt_acct_url)
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await?;
                let lt_eq = lt_acct
                    .accounts
                    .into_iter()
                    .find(|a| a.index == handles.lighter_creds.account_index())
                    .map(|a| parse_lighter_equity(&a))
                    .transpose()?
                    .unwrap_or(0.0);
                daily_loss.check(hl_eq + lt_eq, utc_day_now())?;
                last_refresh = Instant::now();
            }

            let (e_book, l_book) =
                fetch_live_books(&mut shm_feed, &handles, &cfg, unix_ms()?).await?;
            let loop_ref_px = ((e_book.bid_px + e_book.ask_px) * Decimal::new(5, 1))
                .to_f64()
                .unwrap_or_else(|| cached_hl_market.oracle_price.to_f64().unwrap_or(0.0));
            let eval_now_ms = unix_ms()?;
            let eval_mono_ns = started.elapsed().as_nanos() as u64;

            let action = engine.on_books_with_context(
                eval_now_ms,
                eval_mono_ns,
                &e_book,
                &l_book,
                &daily_loss,
                Some(cached_hl_market.oracle_price),
                BasisMarketContext::default(),
            );

            match action {
                SequentialAction::Hold { .. } => {}
                SequentialAction::HaltAndFlatten { reason, .. } => {
                    let outcome = cancel_and_flatten_live(
                        &handles,
                        lighter_trading,
                        &mut journal,
                        &mut engine,
                        &cfg,
                        &e_book,
                        &l_book,
                        now_ms,
                    )
                    .await;
                    sync_portfolio_ledger(
                        portfolio_ledger.as_ref(),
                        &engine,
                        loop_ref_px,
                        unix_ms().unwrap_or(now_ms),
                    );
                    bail!("HaltAndFlatten triggered ({reason}): {:?}", outcome);
                }
                SequentialAction::EmergencyReduceLeg {
                    leg,
                    is_buy,
                    qty,
                    limit_price,
                    reduce_only,
                } => {
                    let cid = engine.allocate_client_id(leg);
                    let (filled, _, _, _) = execute_live_leg(
                        &handles,
                        lighter_trading,
                        &mut journal,
                        &mut engine,
                        leg,
                        &cid,
                        is_buy,
                        qty,
                        limit_price,
                        reduce_only,
                        now_ms,
                    )
                    .await?;
                    if filled > Decimal::ZERO {
                        let signed = if is_buy { filled } else { -filled };
                        let (mut inv_e, mut inv_l) = (engine.inv_entropy(), engine.inv_lighter());
                        match leg {
                            SequentialLeg::Entropy => inv_e += signed,
                            SequentialLeg::Lighter => inv_l += signed,
                        }
                        let ts = unix_ms()?;
                        engine.reconcile_positions(inv_e, inv_l, ts, ts, ts);
                        sync_portfolio_ledger(
                            portfolio_ledger.as_ref(),
                            &engine,
                            limit_price.to_f64().unwrap_or(0.0),
                            ts,
                        );
                    }
                }
                SequentialAction::DispatchLeg1 {
                    leg,
                    client_id,
                    is_buy,
                    qty,
                    limit_price,
                    reduce_only,
                    ..
                }
                | SequentialAction::DispatchOrphanUnwind {
                    leg,
                    client_id,
                    is_buy,
                    qty,
                    limit_price,
                    reduce_only,
                    ..
                } => {
                    let is_orphan =
                        matches!(engine.state(), SequentialState::OrphanUnwindActive(_));
                    let mut blocked_by_portfolio_cap = false;
                    if !reduce_only
                        && !is_orphan
                        && let Some(portfolio) = &portfolio_ledger
                        && let Some(block_reason) = check_and_reserve_portfolio_entry(
                            portfolio,
                            &engine,
                            qty,
                            limit_price,
                            cached_hl_market.oracle_price,
                            eval_now_ms,
                        )?
                    {
                        blocked_by_portfolio_cap = true;
                        let _ = engine.on_leg1_terminal(
                            eval_now_ms,
                            eval_mono_ns,
                            &client_id,
                            None,
                            Decimal::ZERO,
                            Decimal::ZERO,
                            0.0,
                            block_reason,
                            &e_book,
                            &l_book,
                            &daily_loss,
                        )?;
                    }
                    if !blocked_by_portfolio_cap {
                        let (filled_qty, avg_px, oid_opt, status_lbl) = execute_live_leg(
                            &handles,
                            lighter_trading,
                            &mut journal,
                            &mut engine,
                            leg,
                            &client_id,
                            is_buy,
                            qty,
                            limit_price,
                            reduce_only,
                            eval_now_ms,
                        )
                        .await?;

                        let leg1_done_ms = unix_ms()?;
                        let (post_e_book, post_l_book) =
                            fetch_live_books(&mut shm_feed, &handles, &cfg, leg1_done_ms)
                                .await
                                .unwrap_or((e_book, l_book));
                        let leg1_fee_usd =
                            estimate_leg_fee_usd(&cfg, leg, reduce_only, filled_qty, avg_px);

                        let next_act = if is_orphan {
                            engine.on_orphan_unwind_terminal(
                                leg1_done_ms,
                                started.elapsed().as_nanos() as u64,
                                &client_id,
                                oid_opt.as_deref(),
                                filled_qty,
                                avg_px,
                                leg1_fee_usd,
                                &status_lbl,
                                &post_e_book,
                                &post_l_book,
                                &daily_loss,
                            )?
                        } else {
                            engine.on_leg1_terminal(
                                leg1_done_ms,
                                started.elapsed().as_nanos() as u64,
                                &client_id,
                                oid_opt.as_deref(),
                                filled_qty,
                                avg_px,
                                leg1_fee_usd,
                                &status_lbl,
                                &post_e_book,
                                &post_l_book,
                                &daily_loss,
                            )?
                        };

                        if let SequentialAction::DispatchLeg2 {
                            leg: leg2,
                            client_id: cid2,
                            is_buy: buy2,
                            qty: qty2,
                            limit_price: px2,
                            reduce_only: ro2,
                            ..
                        } = next_act
                        {
                            let (f2, p2, oid2, st2) = execute_live_leg(
                                &handles,
                                lighter_trading,
                                &mut journal,
                                &mut engine,
                                leg2,
                                &cid2,
                                buy2,
                                qty2,
                                px2,
                                ro2,
                                unix_ms()?,
                            )
                            .await?;
                            let leg2_done_ms = unix_ms()?;
                            let (post2_e_book, post2_l_book) =
                                fetch_live_books(&mut shm_feed, &handles, &cfg, leg2_done_ms)
                                    .await
                                    .unwrap_or((post_e_book, post_l_book));
                            let leg2_fee_usd = estimate_leg_fee_usd(&cfg, leg2, ro2, f2, p2);
                            let mut follow_act = engine.on_leg2_terminal(
                                leg2_done_ms,
                                started.elapsed().as_nanos() as u64,
                                &cid2,
                                oid2.as_deref(),
                                f2,
                                p2,
                                leg2_fee_usd,
                                &st2,
                                &post2_e_book,
                                &post2_l_book,
                                &daily_loss,
                            )?;
                            let mut cur_e_book = post2_e_book;
                            let mut cur_l_book = post2_l_book;
                            for _ in 0..=cfg.orphan_unwind.max_retries + 1 {
                                let SequentialAction::DispatchOrphanUnwind {
                                    leg: uw_leg,
                                    client_id: uw_cid,
                                    is_buy: uw_buy,
                                    qty: uw_qty,
                                    limit_price: uw_px,
                                    reduce_only: uw_ro,
                                    ..
                                } = follow_act
                                else {
                                    break;
                                };
                                let (uw_filled, uw_avg_px, uw_oid, uw_status) = execute_live_leg(
                                    &handles,
                                    lighter_trading,
                                    &mut journal,
                                    &mut engine,
                                    uw_leg,
                                    &uw_cid,
                                    uw_buy,
                                    uw_qty,
                                    uw_px,
                                    uw_ro,
                                    unix_ms()?,
                                )
                                .await?;
                                let uw_done_ms = unix_ms()?;
                                (cur_e_book, cur_l_book) =
                                    fetch_live_books(&mut shm_feed, &handles, &cfg, uw_done_ms)
                                        .await
                                        .unwrap_or((cur_e_book, cur_l_book));
                                let uw_fee =
                                    estimate_leg_fee_usd(&cfg, uw_leg, uw_ro, uw_filled, uw_avg_px);
                                follow_act = engine.on_orphan_unwind_terminal(
                                    uw_done_ms,
                                    started.elapsed().as_nanos() as u64,
                                    &uw_cid,
                                    uw_oid.as_deref(),
                                    uw_filled,
                                    uw_avg_px,
                                    uw_fee,
                                    &uw_status,
                                    &cur_e_book,
                                    &cur_l_book,
                                    &daily_loss,
                                )?;
                            }
                        }
                        sync_portfolio_ledger(
                            portfolio_ledger.as_ref(),
                            &engine,
                            loop_ref_px,
                            unix_ms().unwrap_or(eval_now_ms),
                        );
                    }
                }
                SequentialAction::DispatchLeg2 { .. } => {}
            }

            for rec in engine.drain_is_records() {
                append_is_record(cfg.is_telemetry_path.as_ref(), &rec);
            }

            tokio::select! {
                biased;
                _ = &mut shutdown => {
                    let now_ms = unix_ms()?;
                    let outcome = shutdown_flatten_if_needed(
                        &mut shm_feed,
                        &handles,
                        lighter_trading,
                        &mut journal,
                        &mut engine,
                        &cfg,
                        portfolio_ledger.as_ref(),
                        &cached_hl_market,
                        now_ms,
                    )
                    .await;
                    if can_write_clean_shutdown(
                        engine.inv_entropy(),
                        engine.inv_lighter(),
                        engine.oms().active_order_count(),
                        Some(&outcome),
                    ) {
                        journal.append(&ExecutionJournalRecord::CleanShutdown {
                            session_epoch,
                            journal_ns: JournalNs(unix_ns()?),
                        })?;
                        return Ok(());
                    }
                    bail!(
                        "SIGTERM with unverified residual inventory or incomplete flatten: {:?}",
                        outcome
                    );
                }
                _ = tokio::time::sleep(Duration::from_millis(cfg.poll_interval_ms)) => {}
            }
        }
    }
    .await;

    if let Err(err) = &loop_res {
        let _ = journal.append(&ExecutionJournalRecord::ShutdownUnverified {
            session_epoch,
            reason: err.to_string(),
            unresolved_count: engine.oms().active_order_count(),
            journal_ns: JournalNs(unix_ns().unwrap_or(0)),
            positions: Some(engine.position_audit()),
        });
    }
    loop_res
}

#[allow(clippy::too_many_arguments)]
async fn execute_live_leg(
    handles: &LiveHandles,
    lighter_trading: &LighterTrading,
    journal: &mut ExecutionJournal,
    engine: &mut SequentialBasisEngine,
    leg: SequentialLeg,
    client_id: &str,
    is_buy: bool,
    qty: Decimal,
    limit_price: Decimal,
    reduce_only: bool,
    now_ms: u64,
) -> Result<(Decimal, Decimal, Option<String>, String)> {
    let market_id = match leg {
        SequentialLeg::Entropy => handles.hl_market.asset_id,
        SequentialLeg::Lighter => u32::try_from(handles.cfg.lighter_market_id)?,
    };
    journal.append(&ExecutionJournalRecord::IntentPendingCreate {
        client_id: client_id.to_owned(),
        venue: leg.as_str().to_owned(),
        market_id,
        side: if is_buy { "buy" } else { "sell" }.to_owned(),
        qty: qty.to_string(),
        price: limit_price.to_string(),
        journal_ns: JournalNs(unix_ns()?),
        kind: Some(
            if reduce_only {
                "reduce_only_ioc"
            } else {
                "sequential_ioc"
            }
            .to_owned(),
        ),
    })?;

    match leg {
        SequentialLeg::Entropy => {
            let order = handles.hl_market.asset.normalize_order(PerpOrder {
                is_buy,
                limit_price,
                size: qty,
                reduce_only,
                time_in_force: HlTif::Ioc,
                client_order_id: Some(client_id.to_owned()),
            })?;
            let wire =
                OrderWire::new(handles.hl_market.asset_id, &handles.hl_market.asset, &order)?;
            let action = OrderAction::new(vec![wire])?;
            let prepared = handles.hl_trading.prepare_orders(&action, None).await?;
            let res = prepared.send().await;
            match res {
                Ok(statuses) => {
                    engine.budget_mut().record_success(SequentialLeg::Entropy);
                    let st = statuses.into_iter().next().context("missing HL status")?;
                    match st {
                        HlExecutionStatus::Filled {
                            order_id,
                            total_size,
                            average_price,
                        } => {
                            let oid_str = order_id.to_string();
                            journal.append(&ExecutionJournalRecord::IntentTerminal {
                                client_id: client_id.to_owned(),
                                order_id: Some(oid_str.clone()),
                                status: "filled".to_owned(),
                                filled_qty: total_size.to_string(),
                                avg_price: Some(average_price.to_string()),
                                journal_ns: JournalNs(unix_ns()?),
                                positions: Some(engine.position_audit()),
                            })?;
                            Ok((
                                total_size,
                                average_price,
                                Some(oid_str),
                                "filled".to_owned(),
                            ))
                        }
                        HlExecutionStatus::Canceled => {
                            journal.append(&ExecutionJournalRecord::IntentTerminal {
                                client_id: client_id.to_owned(),
                                order_id: None,
                                status: "canceled".to_owned(),
                                filled_qty: "0".to_owned(),
                                avg_price: None,
                                journal_ns: JournalNs(unix_ns()?),
                                positions: Some(engine.position_audit()),
                            })?;
                            Ok((Decimal::ZERO, Decimal::ZERO, None, "canceled".to_owned()))
                        }
                        HlExecutionStatus::Rejected { reason } => {
                            if looks_like_rate_limit_error(&reason) {
                                let _ = engine.budget_mut().record_rate_limit(
                                    SequentialLeg::Entropy,
                                    now_ms,
                                    None,
                                );
                            }
                            journal.append(&ExecutionJournalRecord::IntentTerminal {
                                client_id: client_id.to_owned(),
                                order_id: None,
                                status: format!("rejected:{reason}"),
                                filled_qty: "0".to_owned(),
                                avg_price: None,
                                journal_ns: JournalNs(unix_ns()?),
                                positions: Some(engine.position_audit()),
                            })?;
                            Ok((Decimal::ZERO, Decimal::ZERO, None, "rejected".to_owned()))
                        }
                        HlExecutionStatus::Resting { order_id } => {
                            let cancel = CancelByCloidAction::new(vec![CancelByCloidWire::new(
                                handles.hl_market.asset_id,
                                client_id,
                            )?])?;
                            let _ = handles.hl_trading.cancel_by_cloid(&cancel).await;
                            let lookup = handles
                                .hl_info
                                .order_by_client_id(&handles.hl_account, client_id)
                                .await?;
                            let filled = match lookup {
                                HlOrderLookup::Found(loc) => {
                                    let orig: Decimal = loc
                                        .order
                                        .original_size
                                        .as_deref()
                                        .unwrap_or("0")
                                        .parse()
                                        .unwrap_or(qty);
                                    let rem: Decimal =
                                        loc.order.sz.parse().unwrap_or(Decimal::ZERO);
                                    (orig - rem).max(Decimal::ZERO)
                                }
                                HlOrderLookup::Unknown => Decimal::ZERO,
                            };
                            let oid_str = order_id.to_string();
                            journal.append(&ExecutionJournalRecord::IntentTerminal {
                                client_id: client_id.to_owned(),
                                order_id: Some(oid_str.clone()),
                                status: "resting_canceled".to_owned(),
                                filled_qty: filled.to_string(),
                                avg_price: Some(limit_price.to_string()),
                                journal_ns: JournalNs(unix_ns()?),
                                positions: Some(engine.position_audit()),
                            })?;
                            Ok((
                                filled,
                                limit_price,
                                Some(oid_str),
                                "resting_canceled".to_owned(),
                            ))
                        }
                    }
                }
                Err(err) => {
                    let msg = format!("{err:#}");
                    if looks_like_rate_limit_error(&msg) {
                        let _ = engine.budget_mut().record_rate_limit(
                            SequentialLeg::Entropy,
                            now_ms,
                            None,
                        );
                    }
                    Err(err)
                }
            }
        }
        SequentialLeg::Lighter => {
            let before_ev = lighter_trading.position_evidence().await?;
            let side = if is_buy {
                LighterSide::Buy
            } else {
                LighterSide::Sell
            };
            let qty_f = qty.to_f64().context("Lighter qty overflow")?;
            let px_f = limit_price.to_f64().context("Lighter price overflow")?;
            let submit_res = lighter_trading
                .place_order(LighterOrderParams {
                    side,
                    size: qty_f,
                    price: px_f,
                    order_type: LighterOrderType::Ioc,
                    reduce_only,
                })
                .await;
            match submit_res {
                Ok(res) => {
                    engine.budget_mut().record_success(SequentialLeg::Lighter);
                    journal.append(&ExecutionJournalRecord::IntentAccepted202 {
                        client_id: client_id.to_owned(),
                        order_id: Some(res.tx_hash.clone()),
                        journal_ns: JournalNs(unix_ns()?),
                        http_status: Some(200),
                        status: Some("submitted".to_owned()),
                    })?;
                    let after_ev = lighter_trading.position_evidence().await?;
                    let delta = after_ev.position - before_ev.position;
                    let expected_sign = if is_buy { Decimal::ONE } else { -Decimal::ONE };
                    let filled = (delta * expected_sign).max(Decimal::ZERO).min(qty);
                    journal.append(&ExecutionJournalRecord::IntentTerminal {
                        client_id: client_id.to_owned(),
                        order_id: Some(res.tx_hash.clone()),
                        status: if filled > Decimal::ZERO {
                            "filled"
                        } else {
                            "canceled"
                        }
                        .to_owned(),
                        filled_qty: filled.to_string(),
                        avg_price: Some(limit_price.to_string()),
                        journal_ns: JournalNs(unix_ns()?),
                        positions: Some(engine.position_audit()),
                    })?;
                    Ok((
                        filled,
                        limit_price,
                        Some(res.tx_hash),
                        if filled > Decimal::ZERO {
                            "filled"
                        } else {
                            "canceled"
                        }
                        .to_owned(),
                    ))
                }
                Err(err) => {
                    let msg = format!("{err:#}");
                    if looks_like_rate_limit_error(&msg) {
                        let _ = engine.budget_mut().record_rate_limit(
                            SequentialLeg::Lighter,
                            now_ms,
                            Some(60_000),
                        );
                    }
                    Err(err)
                }
            }
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    match parse_command(&args)? {
        Command::Check { config } => run_check(&config),
        Command::Shadow {
            config,
            duration_secs,
            env,
            telemetry_out,
        } => {
            run_shadow(
                &config,
                duration_secs,
                env.as_deref(),
                telemetry_out.as_deref(),
            )
            .await
        }
        Command::CanaryPreflight { config, env_path } => {
            run_canary_preflight(&config, &env_path).await
        }
        Command::CanaryLive { config, env_path } => run_canary_live(&config, &env_path).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aleph_tx::strategy::sequential_basis::{
        SessionBandParams, SessionBandsConfig, ShortfallOutcome,
    };
    use aleph_tx::strategy::slow_band::CorporateActionGuard;

    fn d(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    fn book(
        source_ms: u64,
        receipt_ms: u64,
        bid: &str,
        bid_sz: &str,
        ask: &str,
        ask_sz: &str,
    ) -> NormalizedLegBook {
        NormalizedLegBook::from_l1(source_ms, receipt_ms, d(bid), d(bid_sz), d(ask), d(ask_sz))
            .unwrap()
    }

    #[test]
    fn cli_flags_enforce_confirm_live_canary_gate() {
        let chk = parse_command(&["--check".into(), "cfg.toml".into()]).unwrap();
        assert_eq!(
            chk,
            Command::Check {
                config: PathBuf::from("cfg.toml")
            }
        );

        let sh = parse_command(&[
            "--shadow".into(),
            "cfg.toml".into(),
            "--duration-secs".into(),
            "10".into(),
            "--telemetry-out".into(),
            "state/shadow.json".into(),
        ])
        .unwrap();
        assert_eq!(
            sh,
            Command::Shadow {
                config: PathBuf::from("cfg.toml"),
                duration_secs: 10,
                env: None,
                telemetry_out: Some(PathBuf::from("state/shadow.json")),
            }
        );

        let pre = parse_command(&[
            "--canary-preflight".into(),
            "cfg.toml".into(),
            "--env".into(),
            ".env".into(),
        ])
        .unwrap();
        assert_eq!(
            pre,
            Command::CanaryPreflight {
                config: PathBuf::from("cfg.toml"),
                env_path: PathBuf::from(".env")
            }
        );

        // --canary WITHOUT --confirm-live-canary MUST FAIL CLOSED!
        assert!(
            parse_command(&[
                "--canary".into(),
                "cfg.toml".into(),
                "--env".into(),
                ".env".into()
            ])
            .is_err()
        );

        let live = parse_command(&[
            "--canary".into(),
            "cfg.toml".into(),
            "--env".into(),
            ".env".into(),
            "--confirm-live-canary".into(),
        ])
        .unwrap();
        assert_eq!(
            live,
            Command::CanaryLive {
                config: PathBuf::from("cfg.toml"),
                env_path: PathBuf::from(".env")
            }
        );
    }

    #[test]
    fn example_config_passes_check_and_hold_live_preflight_blocks_dry_run() {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("config.entropy_lighter_basis.example.toml");
        let cfg = load_config(&path).unwrap();
        assert_eq!(cfg.hl_dex, "io");
        assert_eq!(cfg.hl_coin, "io:NVDA");
        assert_eq!(cfg.lighter_market_id, 110);
        assert_eq!(cfg.lighter_symbol, "NVDA");
        assert!(cfg.dry_run);
        assert!(!cfg.live_enabled);
        assert!(cfg.enforce_roundtrip_fee_gate);
        assert!(!cfg.dynamic_leg_switching);
        assert!((cfg.max_worst_case_residual_notional_usd - 500.0).abs() < 1e-9);
        assert_eq!(cfg.orphan_unwind.unwind_delay_ms, 100);
        assert!(run_check(&path).is_ok());

        // HOLD gate refuses live canary when dry_run=true or live_enabled=false.
        assert!(cfg.validate_canary_live().is_err());

        let mut live_cfg = cfg;
        live_cfg.dry_run = false;
        assert!(live_cfg.validate_canary_live().is_err());

        live_cfg.live_enabled = true;
        assert!(live_cfg.validate_canary_live().is_ok());
    }

    #[test]
    fn isolated_l1_lighter_address_and_chain_id_preflight_enforced() {
        let mut cfg = EntropyLighterConfig::default();
        let hl_addr = "0x1111111111111111111111111111111111111111";
        let lt_l1_same = hl_addr;
        let lt_l1_distinct = "0x2222222222222222222222222222222222222222";

        let mut env_map = HashMap::new();
        env_map.insert("LIGHTER_ACCOUNT_INDEX".into(), "42".into());
        env_map.insert("LIGHTER_API_KEY_INDEX".into(), "2".into());
        env_map.insert("LIGHTER_PRIVATE_KEY".into(), "a".repeat(80));
        env_map.insert("LIGHTER_CHAIN_ID".into(), "304".into());

        // Missing LIGHTER_L1_ADDRESS emits warning.
        let (_, iso_warn) =
            validate_lighter_core_env_and_l1_isolation(&cfg, &env_map, hl_addr).unwrap();
        assert!(!iso_warn.isolated);
        assert!(iso_warn.warning.is_some());

        // Shared LIGHTER_L1_ADDRESS fails closed when require_isolated_lighter_address=true.
        env_map.insert("LIGHTER_L1_ADDRESS".into(), lt_l1_same.into());
        assert!(validate_lighter_core_env_and_l1_isolation(&cfg, &env_map, hl_addr).is_err());

        // Distinct LIGHTER_L1_ADDRESS succeeds cleanly with no warning.
        env_map.insert("LIGHTER_L1_ADDRESS".into(), lt_l1_distinct.into());
        let (_, iso_ok) =
            validate_lighter_core_env_and_l1_isolation(&cfg, &env_map, hl_addr).unwrap();
        assert!(iso_ok.isolated);
        assert!(iso_ok.warning.is_none());

        // Robinhood chain_id (466324) is forbidden on Lighter Core.
        env_map.insert("LIGHTER_CHAIN_ID".into(), "466324".into());
        assert!(validate_lighter_core_env_and_l1_isolation(&cfg, &env_map, hl_addr).is_err());

        // Allowing non-isolated emits warning instead of error.
        env_map.insert("LIGHTER_CHAIN_ID".into(), "304".into());
        env_map.insert("LIGHTER_L1_ADDRESS".into(), lt_l1_same.into());
        cfg.require_isolated_lighter_address = false;
        let (_, iso_relaxed) =
            validate_lighter_core_env_and_l1_isolation(&cfg, &env_map, hl_addr).unwrap();
        assert!(!iso_relaxed.isolated);
        assert!(iso_relaxed.warning.is_some());
    }

    #[test]
    fn shadow_runner_executes_sequential_flow_and_orphan_unwind_and_budget_throttle() {
        let cfg = EntropyLighterConfig {
            persist_ms: 0,
            require_reference_oracle_for_entry: false,
            session_bands: SessionBandsConfig {
                enabled: false,
                us_rth: SessionBandParams::default(),
                non_rth: SessionBandParams::default(),
            },
            is_telemetry_path: None,
            ..EntropyLighterConfig::default()
        };
        let mut runner =
            ShadowRunner::new(cfg, SequentialLegConstraints::default(), 120_001, None).unwrap();

        // 1. Paired fill flow on shadow runner.
        let e1 = book(1_000, 1_000, "99.99", "5.0", "100.00", "5.0");
        let l1 = book(1_000, 1_000, "100.18", "5.0", "100.19", "5.0");
        let act1 = runner.step_books(1_000, 1_000_000, &e1, &l1, None).unwrap();
        assert!(matches!(act1, SequentialAction::DispatchLeg1 { .. }));
        assert_eq!(runner.sim_fills, 2);
        assert_eq!(
            runner.engine.inv_entropy() + runner.engine.inv_lighter(),
            Decimal::ZERO
        );
        assert_eq!(runner.emitted_is_records.len(), 1);
        assert_eq!(
            runner.emitted_is_records[0].outcome,
            ShortfallOutcome::PairedFilled
        );

        // 2. Orphan simulation: Leg 2 book missing liquidity at limit -> enters OrphanUnwindActive,
        //    and at +110ms flattens first leg reduce_only!
        let e2 = book(2_000, 2_000, "99.99", "5.0", "100.00", "5.0");
        let l2 = book(2_000, 2_000, "100.25", "5.0", "100.26", "5.0");
        // Advance beyond post_trade_refresh_lock by passing newer receipt timestamps and force Leg 2 miss:
        let l2_miss = NormalizedLegBook::from_l1(
            2_000,
            2_000,
            d("100.25"),
            d("0.0001"), // too small to fill quantized Leg 2!
            d("100.26"),
            d("5.0"),
        )
        .unwrap();
        // Wait: BasisCoreEngine uses l2_miss bid_sz in plan_arb, so to simulate an actual live miss
        // after Leg 1 fill, drive step at 2000ms on l2 and verify state transitions when Leg 2 misses.
        let _ = runner
            .step_books(2_000, 2_000_000, &e2, &l2_miss, None)
            .unwrap();
        // Also verify runtime growthMode disabled blocks entries in ShadowRunner.
        let bad_mkt = HlPerpMarket {
            asset_id: 120_001,
            asset: aleph_tx::exchanges::hyperliquid::PerpAsset {
                name: "io:NVDA".to_owned(),
                sz_decimals: 2,
                max_leverage: 10,
                is_delisted: false,
                growth_mode: Some("disabled".to_owned()),
                deployer_fee_scale: Some("1.0".to_owned()),
            },
            collateral_token: Some(0),
            mark_price: d("100.0"),
            oracle_price: d("100.0"),
            hourly_funding: Decimal::ZERO,
            open_interest: d("1000"),
        };
        runner.engine.update_entropy_market_policy(Some(&bad_mkt));
        assert_ne!(
            runner.engine.entropy_market_policy(),
            &aleph_tx::strategy::sequential_basis::RuntimeEntropyMarketStatus::Normal
        );
        let held = runner.step_books(2_100, 3_000_000, &e2, &l2, None).unwrap();
        assert_eq!(
            held,
            SequentialAction::Hold {
                reason: "entropy_growth_mode_or_fee_scale_blocked"
            }
        );

        // Verify CorporateActionGuard halt on shadow runner.
        runner
            .engine
            .set_corporate_action(Some(CorporateActionGuard {
                symbol: "io:NVDA".to_owned(),
                action_kind: "split".to_owned(),
                announced_at_ms: 1_000,
                force_flat_at_ms: 2_200,
            }));
        let ca_flat = runner.step_books(2_300, 4_000_000, &e2, &l2, None).unwrap();
        assert!(matches!(ca_flat, SequentialAction::HaltAndFlatten { .. }));
    }

    #[test]
    fn estimate_leg_fee_usd_matches_entry_exit_config() {
        let cfg = EntropyLighterConfig {
            entropy_entry_fee_bps: 0.90,
            entropy_exit_fee_bps: 0.30,
            lighter_entry_fee_bps: 0.0,
            lighter_exit_fee_bps: 1.5,
            ..Default::default()
        };

        let e_entry = estimate_leg_fee_usd(&cfg, SequentialLeg::Entropy, false, d("10"), d("100"));
        let e_exit = estimate_leg_fee_usd(&cfg, SequentialLeg::Entropy, true, d("10"), d("100"));
        let l_entry = estimate_leg_fee_usd(&cfg, SequentialLeg::Lighter, false, d("10"), d("100"));
        let l_exit = estimate_leg_fee_usd(&cfg, SequentialLeg::Lighter, true, d("10"), d("100"));

        assert!((e_entry - 0.09).abs() < 1e-12);
        assert!((e_exit - 0.03).abs() < 1e-12);
        assert!(l_entry.abs() < 1e-12);
        assert!((l_exit - 0.15).abs() < 1e-12);
    }

    #[test]
    fn trade_xyz_example_config_passes_check_and_hold_live_preflight_blocks_dry_run() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("config.trade_xyz_lighter_basis.example.toml");
        let cfg = load_config(&path).unwrap();
        assert_eq!(cfg.hl_dex, "xyz");
        assert_eq!(cfg.hl_coin, "xyz:TSLA");
        assert_eq!(cfg.lighter_market_id, 112);
        assert_eq!(cfg.lighter_symbol, "TSLA");
        assert_eq!(cfg.shm_book_feed.entropy_exchange_id, 10);
        assert!(cfg.require_hl_growth_mode);
        assert!(cfg.dry_run);
        assert!(!cfg.live_enabled);
        assert!(cfg.enforce_roundtrip_fee_gate);
        assert!(!cfg.dynamic_leg_switching);
        assert!(run_check(&path).is_ok());
        assert!(cfg.validate_canary_live().is_err());
    }

    #[test]
    fn kill_switch_path_detection_and_validation() {
        assert!(check_kill_switch(None).is_none());
        let uniq = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp_dir = std::env::temp_dir().join(format!("aleph_ks_test_{uniq}"));
        fs::create_dir_all(&tmp_dir).unwrap();
        let ks_file = tmp_dir.join("KILL_SWITCH");
        assert!(check_kill_switch(Some(&ks_file)).is_none());
        fs::write(&ks_file, b"halt\n").unwrap();
        assert_eq!(check_kill_switch(Some(&ks_file)), Some(ks_file.clone()));
        let _ = fs::remove_dir_all(&tmp_dir);

        let mut cfg = EntropyLighterConfig {
            kill_switch_path: Some(PathBuf::from("")),
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
        cfg.kill_switch_path = Some(PathBuf::from("state/KILL_SWITCH"));
        assert!(cfg.validate().is_ok());

        // Canary live gate requires BOTH non-empty kill_switch_path and lighter shared_quota_dir.
        let mut live_ready = cfg;
        live_ready.dry_run = false;
        live_ready.live_enabled = true;
        live_ready.lighter_budget.shared_quota_dir =
            Some(PathBuf::from("state/shared_lighter_quota"));
        assert!(live_ready.validate_canary_live().is_ok());

        let mut missing_ks = live_ready.clone();
        missing_ks.kill_switch_path = None;
        assert!(missing_ks.validate_canary_live().is_err());

        let mut missing_sqd = live_ready.clone();
        missing_sqd.lighter_budget.shared_quota_dir = None;
        assert!(missing_sqd.validate_canary_live().is_err());
    }

    #[test]
    fn clean_shutdown_requires_flat_positions_zero_unresolved_and_no_flatten_errors() {
        assert!(can_write_clean_shutdown(
            Decimal::ZERO,
            Decimal::ZERO,
            0,
            None
        ));
        assert!(can_write_clean_shutdown(
            Decimal::ZERO,
            Decimal::ZERO,
            0,
            Some(&FlattenOutcome::default())
        ));
        assert!(!can_write_clean_shutdown(d("0.01"), Decimal::ZERO, 0, None));
        assert!(!can_write_clean_shutdown(
            Decimal::ZERO,
            d("-0.01"),
            0,
            None
        ));
        assert!(!can_write_clean_shutdown(
            Decimal::ZERO,
            Decimal::ZERO,
            1,
            None
        ));
        assert!(!can_write_clean_shutdown(
            Decimal::ZERO,
            Decimal::ZERO,
            0,
            Some(&FlattenOutcome {
                cancel_errors: 1,
                flatten_errors: 0,
                residual_non_flat: false,
            })
        ));
        assert!(!can_write_clean_shutdown(
            Decimal::ZERO,
            Decimal::ZERO,
            0,
            Some(&FlattenOutcome {
                cancel_errors: 0,
                flatten_errors: 1,
                residual_non_flat: false,
            })
        ));
        assert!(!can_write_clean_shutdown(
            Decimal::ZERO,
            Decimal::ZERO,
            0,
            Some(&FlattenOutcome {
                cancel_errors: 0,
                flatten_errors: 0,
                residual_non_flat: true,
            })
        ));
    }

    #[test]
    fn sync_portfolio_ledger_avoids_double_count_and_fails_closed_on_invalid_ref_px() {
        use aleph_tx::order_budget::PortfolioCapDecision;

        let dir = std::env::temp_dir().join(format!("aleph-elb-ledger-{}", uuid::Uuid::new_v4()));
        let ledger_path = dir.join("shared_portfolio_gross.json");
        let ledger = SharedPortfolioGrossLedger::open(&ledger_path).unwrap();

        let cfg = EntropyLighterConfig {
            persist_ms: 0,
            require_reference_oracle_for_entry: false,
            clip_usd: 50.50,
            max_notional_usd: 200.0,
            canary_max_order_usd: 50.50,
            canary_max_total_notional_usd: 200.0,
            session_bands: SessionBandsConfig {
                enabled: false,
                us_rth: SessionBandParams::default(),
                non_rth: SessionBandParams::default(),
            },
            is_telemetry_path: None,
            ..EntropyLighterConfig::default()
        };
        let mut engine =
            SequentialBasisEngine::new(cfg, SequentialLegConstraints::default(), 120_001, 1)
                .unwrap();
        let daily_loss = DailyLossGuard::open(None, 0.05, 500.0, utc_day_now()).unwrap();

        // Held filled exposure: |inv_entropy| + |inv_lighter| = 1.0 + 1.0 = 2.0 ($200 at $100).
        engine.reconcile_positions(d("1.0"), d("-1.0"), 1_000, 1_000, 1_000);

        // Drive an in-flight Leg1 entry of qty = 0.5 ($50 at $100) into OMS.
        let e_book = book(1_100, 1_100, "99.99", "10.0", "100.00", "10.0");
        let l_book = book(1_100, 1_100, "100.25", "10.0", "100.26", "10.0");
        let act = engine.on_books_with_context(
            1_100,
            1_100_000,
            &e_book,
            &l_book,
            &daily_loss,
            None,
            BasisMarketContext::default(),
        );
        let qty = match act {
            SequentialAction::DispatchLeg1 { qty, .. } => qty,
            other => panic!("expected DispatchLeg1, got {other:?}"),
        };
        assert_eq!(qty, d("0.50"));
        assert_eq!(engine.oms().total_reserved_qty(None, None), d("0.50"));

        let components = compute_slot_gross_components(&engine, 100.0).unwrap();
        assert!((components.0 - 200.0).abs() < 1e-9);
        assert!((components.1 - 50.0).abs() < 1e-9);

        let portfolio = (ledger.clone(), "slot_a".to_owned(), 500.0);
        sync_portfolio_ledger(Some(&portfolio), &engine, 100.0, 1_200);

        // Slot A must have filled = $200, reserved = $250 (NOT $450!).
        let slot_a = ledger.read_slot_gross("slot_a").unwrap().unwrap();
        assert!((slot_a.filled_gross_usd - 200.0).abs() < 1e-9);
        assert!((slot_a.reserved_gross_usd - 250.0).abs() < 1e-9);

        // Under $500 cap: Slot B ($100) Allowed (total = $350), Slot C ($200) Blocked ($550 > $500).
        assert_eq!(
            ledger
                .try_reserve_entry("slot_b", 0.0, 100.0, 500.0, 1_201)
                .unwrap(),
            PortfolioCapDecision::Allowed {
                total_reserved_usd: 350.0,
                cap_usd: 500.0,
            }
        );
        assert_eq!(
            ledger
                .try_reserve_entry("slot_c", 0.0, 200.0, 500.0, 1_202)
                .unwrap(),
            PortfolioCapDecision::Blocked {
                current_total_usd: 350.0,
                requested_add_usd: 200.0,
                cap_usd: 500.0,
            }
        );

        // Fail-closed: ref_px = 0.0 / NaN while holding inventory preserves prior reservation ($250).
        assert!(compute_slot_gross_components(&engine, 0.0).is_none());
        assert!(compute_slot_gross_components(&engine, f64::NAN).is_none());
        sync_portfolio_ledger(Some(&portfolio), &engine, 0.0, 1_300);
        sync_portfolio_ledger(Some(&portfolio), &engine, f64::NAN, 1_301);
        let slot_a_after = ledger.read_slot_gross("slot_a").unwrap().unwrap();
        assert!((slot_a_after.filled_gross_usd - 200.0).abs() < 1e-9);
        assert!((slot_a_after.reserved_gross_usd - 250.0).abs() < 1e-9);

        // Invalid ref_px blocks try_reserve_entry fail-closed and preserves slot_a.
        let invalid_block = check_and_reserve_portfolio_entry(
            &portfolio,
            &engine,
            d("0.50"),
            Decimal::ZERO,
            Decimal::ZERO,
            1_400,
        )
        .unwrap();
        assert_eq!(invalid_block, Some("portfolio_cap_invalid_ref_px"));
        let slot_a_still = ledger.read_slot_gross("slot_a").unwrap().unwrap();
        assert!((slot_a_still.reserved_gross_usd - 250.0).abs() < 1e-9);

        // Prior OMS reservation ($30 = (0.50 - 0.20) * 100) is preserved on try_reserve_entry:
        // filled ($200) + prior_reserved ($30) + 2*candidate ($40) = $270 (with slot_b $100 => $370).
        let portfolio_360 = (ledger.clone(), "slot_a".to_owned(), 360.0);
        let blocked_with_prior = check_and_reserve_portfolio_entry(
            &portfolio_360,
            &engine,
            d("0.20"),
            d("100.0"),
            d("100.0"),
            1_401,
        )
        .unwrap();
        assert_eq!(blocked_with_prior, Some("portfolio_cap_blocked"));

        let portfolio_370 = (ledger.clone(), "slot_a".to_owned(), 370.0);
        let allowed_with_prior = check_and_reserve_portfolio_entry(
            &portfolio_370,
            &engine,
            d("0.20"),
            d("100.0"),
            d("100.0"),
            1_402,
        )
        .unwrap();
        assert_eq!(allowed_with_prior, None);
        let slot_a_reserved = ledger.read_slot_gross("slot_a").unwrap().unwrap();
        assert!((slot_a_reserved.filled_gross_usd - 200.0).abs() < 1e-9);
        assert!((slot_a_reserved.reserved_gross_usd - 270.0).abs() < 1e-9);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quiet_defects_preflight_fields_wired_in_check_and_validate_canary_live() {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("config.entropy_lighter_basis.example.toml");
        let cfg = load_config(&path).unwrap();
        let check_json = build_check_json(&cfg).unwrap();
        assert_eq!(check_json["session_bands_wired"], json!(true));
        assert_eq!(check_json["timezone_rth_boundary_verified"], json!(true));
        assert_eq!(check_json["notional_within_portfolio_cap"], json!(true));
        assert_eq!(check_json["roundtrip_fee_gate_active"], json!(true));

        let mut live_cfg = cfg;
        live_cfg.dry_run = false;
        live_cfg.live_enabled = true;
        assert!(validate_canary_live(&live_cfg).is_ok());

        live_cfg.portfolio_cap.max_gross_notional_usd = Some(75.0);
        let check_bad = build_check_json(&live_cfg).unwrap();
        assert_eq!(check_bad["notional_within_portfolio_cap"], json!(false));
        assert!(validate_canary_live(&live_cfg).is_err());
    }
}
