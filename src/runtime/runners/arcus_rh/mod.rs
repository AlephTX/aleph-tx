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

mod cli;
mod emergency;
mod fills;
mod lighter_ws;
mod live;
mod live_ops;
mod live_tick;
mod preflight;
mod reconcile;
#[cfg(test)]
mod tests;
mod venues;
mod wire;

use crate::exchange::Side as LighterSide;
use crate::exchanges::arcus::{
    self, CancelLeasePolicy, ExecutionError, Network as ArcusNetwork, Side as ArcusSide,
    private_ws::ArcusWsPosition,
};
use crate::exchanges::lighter::trading::LighterDomain;
use crate::order_budget::{
    ARCUS_IP_WEIGHT_FILLS_BASE, ARCUS_LIST_PAGE_MAX_ROWS, DEFAULT_SHARED_QUOTA_CAPACITY,
    IpReadBucketGuard, LighterStandardBudget, LighterTxType, SharedQuotaBacking,
    arcus_fills_post_flight_weight,
};
use crate::shm_reader::ShmReader;
use crate::strategy::arcus_rh_turnover::{
    ArcusRhTurnoverConfig, ArcusRhTurnoverEngine, OrderSide, VenueBook,
};
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

pub use cli::{Command, parse_command, run_cli};
pub use preflight::{load_config, run_canary_preflight, run_check, validate_l1_address_isolation};

pub(crate) const USAGE: &str = "Usage: arcus_rh_turnover --check <config.toml> | --probe-public [--samples N] [--arcus-symbol S] [--rh-market-id ID] | --replay <config.toml> --tape <jsonl> [--strict-through-prob P] | --shadow <config.toml> [--duration-secs N] | --canary-preflight <config.toml> --env <env_file> | --canary <config.toml> --env <env_file> --confirm-live-canary | --flatten-once <config.toml> --env <env_file> --confirm-live-canary";

pub(crate) const CRED_KEYS: &[&str] = &[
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

/// Complete-backfill rounds (1 s apart) allowed for a terminal order whose venue-reported fill
/// has not appeared on `/v1/fills` before the canary fails closed.
pub(crate) const MAX_UNAPPLIED_TERMINAL_FILL_ROUNDS: u32 = 10;

/// Maximum rows per Arcus list page (`limit` max of `/v1/fills`, `/v1/orders`, `/v1/openOrders`).
pub(crate) const ARCUS_LIST_PAGE_LIMIT: u16 = 1_000;
const _: () = assert!(ARCUS_LIST_PAGE_LIMIT as usize == ARCUS_LIST_PAGE_MAX_ROWS);

/// Arcus rejects `from`/`to` below `1e14` microseconds with a 400.
pub(crate) const ARCUS_MIN_HISTORY_BOUND_US: u64 = 100_000_000_000_000;

/// Rows per `/v1/fills` page: the documented maximum.
pub(crate) const FILLS_PAGE_LIMIT: u16 = ARCUS_LIST_PAGE_LIMIT;
/// Pages read per backfill before the window counts as structurally too large (2,000 rows).
pub(crate) const FILLS_MAX_PAGES: u32 = 2;
/// Worst-case IP weight of one fills page: base `20` plus the `floor(rows / 20)` post-flight
/// charge on a full page (<https://docs.arcus.xyz/api-reference/rate-limits.md>).
pub(crate) const FILLS_PAGE_MAX_WEIGHT: u32 =
    ARCUS_IP_WEIGHT_FILLS_BASE + arcus_fills_post_flight_weight(FILLS_PAGE_LIMIT as usize);
/// Worst-case IP weight of one complete backfill: every page full.
pub(crate) const FILLS_BACKFILL_MAX_WEIGHT: u32 = FILLS_MAX_PAGES * FILLS_PAGE_MAX_WEIGHT;
const _: () = assert!(FILLS_PAGE_MAX_WEIGHT == 70);
const _: () = assert!(FILLS_BACKFILL_MAX_WEIGHT == 140);
/// Longest wait for the IP bucket to fund a mandatory backfill before failing closed.
pub(crate) const MAX_FILLS_BUDGET_WAIT_MS: u64 = 30_000;

pub(crate) use crate::runtime::runners::common_preflight::latency_stats_ms;

pub(crate) fn arcus_network(network: &str) -> Result<ArcusNetwork> {
    match network {
        "mainnet" => Ok(ArcusNetwork::Mainnet),
        "testnet" => Ok(ArcusNetwork::Testnet),
        other => bail!("unsupported network '{other}'"),
    }
}

pub(crate) fn lighter_hedge_base_url(network: &str, lighter_domain: &str) -> Result<&'static str> {
    match (network, lighter_domain) {
        ("mainnet", "robinhood") => Ok(LighterDomain::RobinhoodMainnet.rest_url()),
        ("mainnet", "core") => Ok(LighterDomain::CoreMainnet.rest_url()),
        ("testnet", "robinhood" | "core") => Ok(LighterDomain::CoreTestnet.rest_url()),
        _ => bail!("unsupported network/lighter_domain '{network}/{lighter_domain}'"),
    }
}

pub(crate) fn build_http_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .user_agent("AlephTX/ArcusRhTurnover")
        .build()?)
}

pub(crate) fn to_arcus_venue_book(book: &arcus::Book, receipt_ms: u64) -> Result<VenueBook> {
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

pub(crate) fn read_shm_book_raw(
    reader: &mut ShmReader,
    symbol_id: u16,
    exchange_id: u8,
    now_ms: u64,
) -> VenueBook {
    let msg = reader.read_slot(symbol_id, exchange_id).unwrap_or_default();
    VenueBook {
        bid_px: msg.bid_price,
        ask_px: msg.ask_price,
        bid_sz: msg.bid_size,
        ask_sz: msg.ask_size,
        source_ms: msg.timestamp_ns / 1_000_000,
        receipt_ms: now_ms,
    }
}

pub(crate) fn read_shm_books_raw(
    reader: &mut ShmReader,
    cfg: &ArcusRhTurnoverConfig,
    now_ms: u64,
) -> (VenueBook, VenueBook) {
    (
        read_shm_book_raw(reader, cfg.symbol_id, cfg.arcus_exchange_id, now_ms),
        read_shm_book_raw(reader, cfg.symbol_id, cfg.lighter_rh_exchange_id, now_ms),
    )
}

/// Subtract confirmed own `Open` / `PendingCancel` Arcus quotes from L2 SHM depth before
/// quoting and markout evaluation (never deducting unconfirmed `PendingCreate` / `GatewayAccepted202`).
/// Fails closed (returns an invalid zeroed book) if own resting size exhausts all visible depth.
pub(crate) fn strip_arcus_own_resting_book(
    oms: &crate::strategy::arcus_rh_turnover::ArcusMakerOms,
    book: VenueBook,
    depth_reader: Option<&aleph_shm::ShmDepthReader>,
    symbol_id: u16,
    exchange_id: u8,
    tick_size: f64,
) -> VenueBook {
    use crate::runtime::own_order_book::{
        BookLevel, OwnOrderBookState, OwnOrderQuote, strip_own_resting_orders_with_tolerance,
    };
    use crate::strategy::arcus_rh_turnover::{MakerOrderState, OrderSide};
    use aleph_exec::OmsSide;
    use rust_decimal::prelude::{FromPrimitive, ToPrimitive};

    let Some(dr) = depth_reader else {
        return book;
    };
    if !book.is_valid() {
        return book;
    }
    let Some(snap) = dr.read_depth(symbol_id, exchange_id) else {
        return book;
    };
    let mut own = Vec::new();
    for ord in oms.all_orders() {
        let state = match ord.state {
            MakerOrderState::Open => OwnOrderBookState::Resting,
            MakerOrderState::PendingCancel => OwnOrderBookState::PendingCancel,
            MakerOrderState::PendingCreate | MakerOrderState::GatewayAccepted202 => continue,
        };
        if let (Some(price), Some(remaining_qty)) = (
            Decimal::from_f64(ord.price),
            Decimal::from_f64(ord.remaining_qty),
        ) && price > Decimal::ZERO
            && remaining_qty > Decimal::ZERO
        {
            own.push(OwnOrderQuote {
                side: match ord.side {
                    OrderSide::Buy => OmsSide::Buy,
                    OrderSide::Sell => OmsSide::Sell,
                },
                price,
                remaining_qty,
                state,
            });
        }
    }
    if own.is_empty() {
        return book;
    }
    let to_levels = |levels: &[aleph_shm::PriceLevel]| -> Vec<BookLevel> {
        levels
            .iter()
            .filter_map(|l| {
                let p = Decimal::from_f64(l.price)?;
                let q = Decimal::from_f64(l.size)?;
                (p > Decimal::ZERO && q > Decimal::ZERO).then_some(BookLevel { price: p, qty: q })
            })
            .collect()
    };
    let raw_bids = to_levels(&snap.bids);
    let raw_asks = to_levels(&snap.asks);
    let tol = Decimal::from_f64((tick_size * 0.25).max(0.0)).unwrap_or(Decimal::ZERO);
    let stripped = strip_own_resting_orders_with_tolerance(&raw_bids, &raw_asks, &own, tol);
    if !stripped.is_valid() {
        return VenueBook {
            bid_px: 0.0,
            bid_sz: 0.0,
            ask_px: 0.0,
            ask_sz: 0.0,
            ..book
        };
    }
    let Some(b0) = stripped.bids().first() else {
        return VenueBook {
            bid_px: 0.0,
            bid_sz: 0.0,
            ask_px: 0.0,
            ask_sz: 0.0,
            ..book
        };
    };
    let Some(a0) = stripped.asks().first() else {
        return VenueBook {
            bid_px: 0.0,
            bid_sz: 0.0,
            ask_px: 0.0,
            ask_sz: 0.0,
            ..book
        };
    };
    VenueBook {
        bid_px: b0.price.to_f64().unwrap_or(0.0),
        bid_sz: b0.qty.to_f64().unwrap_or(0.0),
        ask_px: a0.price.to_f64().unwrap_or(0.0),
        ask_sz: a0.qty.to_f64().unwrap_or(0.0),
        ..book
    }
}

pub(crate) fn read_env_map(path: &Path) -> Result<HashMap<String, String>> {
    crate::runtime::app_harness::load_credential_env_map(path, CRED_KEYS)
}

pub(crate) fn build_rh_budget(cfg: &ArcusRhTurnoverConfig) -> Result<LighterStandardBudget> {
    let mut rh_budget = LighterStandardBudget::new(45, 60_000, 1)?.with_tx_type_soft_cap(28)?;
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

/// Lighter size step `10^-size_decimals` (`orderBookDetails.size_decimals`).
pub(crate) fn rh_size_step(size_decimals: u8) -> Result<Decimal> {
    ensure!(
        size_decimals <= 12,
        "Lighter-RH size_decimals {size_decimals} out of range"
    );
    Ok(Decimal::new(1, u32::from(size_decimals)))
}

/// Require `lot_size` to be a whole multiple of both venues' size steps.
pub(crate) fn validate_lot_size_steps(
    lot_size: f64,
    arcus_step: Decimal,
    rh_step: Decimal,
) -> Result<()> {
    validate_lot_multiple(lot_size, arcus_step, "Arcus stepSize")?;
    validate_lot_multiple(lot_size, rh_step, "Lighter-RH size step")
}

pub(crate) fn validate_lot_multiple(lot_size: f64, step: Decimal, venue: &str) -> Result<()> {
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

pub(crate) fn decimal_from_f64_exact(val: f64) -> Result<Decimal> {
    ensure!(val.is_finite(), "non-finite decimal conversion");
    let raw = val.to_string();
    if raw.contains(['e', 'E']) {
        Decimal::from_scientific(&raw)
            .with_context(|| format!("Decimal scientific conversion failed for {val}"))
    } else {
        raw.parse::<Decimal>()
            .with_context(|| format!("Decimal conversion failed for {val}"))
    }
}

pub(crate) fn quantize_rh_hedge_params(
    raw_qty: f64,
    raw_px: f64,
    lot_size: f64,
    tick_size: f64,
    side: OrderSide,
) -> Result<(Decimal, Decimal)> {
    let lot_dec = decimal_from_f64_exact(lot_size)?;
    let tick_dec = decimal_from_f64_exact(tick_size)?;
    let snap_eps = Decimal::new(1, 9);
    let snap_grid = |v: Decimal, step: Decimal| -> Result<Decimal> {
        let ratio = v.checked_div(step).context("grid ratio overflow")?;
        if (ratio - ratio.round()).abs() < snap_eps {
            ratio
                .round()
                .checked_mul(step)
                .context("grid snap overflow")
        } else {
            Ok(v)
        }
    };
    let qty_raw_dec = snap_grid(decimal_from_f64_exact(raw_qty)?, lot_dec)?;
    let px_raw_dec = snap_grid(decimal_from_f64_exact(raw_px)?, tick_dec)?;
    let lots = crate::runtime::live_dispatch::decimal_to_size_lots(qty_raw_dec, lot_dec)?;
    let ticks = crate::runtime::live_dispatch::decimal_to_price_ticks(
        px_raw_dec,
        tick_dec,
        side == OrderSide::Buy,
    )?;
    let qty_dec = crate::runtime::live_dispatch::size_lots_to_decimal(lots, lot_dec)?;
    let px_dec = crate::runtime::live_dispatch::price_ticks_to_decimal(ticks, tick_dec)?;
    Ok((qty_dec, px_dec))
}

pub(crate) fn to_arcus_side(side: OrderSide) -> ArcusSide {
    match side {
        OrderSide::Buy => ArcusSide::Buy,
        OrderSide::Sell => ArcusSide::Sell,
    }
}

pub(crate) fn to_lighter_side(side: OrderSide) -> LighterSide {
    match side {
        OrderSide::Buy => LighterSide::Buy,
        OrderSide::Sell => LighterSide::Sell,
    }
}

pub(crate) fn build_cancel_lease_policy(cfg: &ArcusRhTurnoverConfig) -> CancelLeasePolicy {
    CancelLeasePolicy {
        lifetime: Duration::from_secs(cfg.cancel_lease_lifetime_secs),
        refresh_after: Duration::from_secs(cfg.cancel_lease_refresh_after_secs),
        stop_before_expiry: Duration::from_secs(cfg.cancel_lease_stop_before_expiry_secs),
        max_clock_step: Duration::from_secs(2),
    }
}

pub(crate) fn parse_retry_after_ms(msg: &str) -> Option<u64> {
    let (_, tail) = msg.split_once("retryAfterMs")?;
    let value = tail
        .trim_start_matches('"')
        .trim_start()
        .strip_prefix([':', '='])?
        .trim_start();
    let value = value.strip_prefix('"').unwrap_or(value);
    let digits = value
        .split(|c: char| c.is_ascii_whitespace() || matches!(c, ',' | '}' | ']' | ')' | '"'))
        .next()?;
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Returns `Some(retry_after_ms)` if the error represents HTTP 429 / HTTP 405 / rate limit.
pub(crate) fn classify_rate_limit_error(err: &anyhow::Error) -> Option<Option<u64>> {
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
                if crate::order_budget::looks_like_rate_limit_error(message)
                    || crate::order_budget::mentions_http_status(message, "405") =>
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
    if crate::order_budget::looks_like_rate_limit_error(&text)
        || crate::order_budget::mentions_http_status(&text, "405")
    {
        return Some(parse_retry_after_ms(&text));
    }
    None
}

pub(crate) fn is_order_not_found_error(err: &anyhow::Error) -> bool {
    if let Some(ExecutionError::Rejected { message, .. }) = err.downcast_ref::<ExecutionError>() {
        let up = message.to_ascii_uppercase();
        return up.contains("ORDER_NOT_FOUND") || up.contains("NOT FOUND");
    }
    let up = err.to_string().to_ascii_uppercase();
    up.contains("ORDER_NOT_FOUND")
}

/// Cumulative filled quantity of an Arcus order, `originalSize - remainingSize` per the order
/// schema. Inconsistent sizes leave the cumulative fill unknown.
pub(crate) fn arcus_filled_qty(original_size: Decimal, remaining_size: Decimal) -> Option<f64> {
    if original_size <= Decimal::ZERO
        || remaining_size < Decimal::ZERO
        || remaining_size > original_size
    {
        return None;
    }
    original_size.checked_sub(remaining_size)?.to_f64()
}

pub(crate) fn signed_ws_position(pos: &ArcusWsPosition) -> f64 {
    let raw = pos.size.to_f64().unwrap_or(0.0);
    if (pos.side.eq_ignore_ascii_case("SHORT") && raw > 0.0)
        || (pos.side.eq_ignore_ascii_case("LONG") && raw < 0.0)
    {
        -raw
    } else {
        raw
    }
}

pub(crate) fn bail_if_rate_limited(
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

pub(crate) async fn dispatch_arcus_cancel<C: aleph_domain::Clock + 'static>(
    ws_first: bool,
    gateway: &mut crate::runtime::live_gateway::LiveVenueGateway<C>,
    api: &dyn venues::CanaryVenueApi,
    client_id: &str,
    order_id: Option<&str>,
    clock: &C,
) -> crate::strategy::arcus_rh_turnover::CancelRpcOutcome {
    if ws_first && api.arcus_gateway_components().is_some() {
        return crate::runtime::arcus_gateway::dispatch_arcus_cancel_via_gateway(
            gateway,
            api.arcus_market_id(),
            client_id,
            order_id,
        )
        .await;
    }
    let mut trace = aleph_domain::LatencyTrace::new();
    let t_dec = clock.now_monotonic_ns();
    trace.set_strategy_decision(t_dec);
    trace.set_risk_admitted(t_dec);
    let res = if let Some(oid) = order_id {
        api.arcus_cancel_by_order_id(oid).await
    } else {
        api.arcus_cancel_by_client_id(client_id).await
    };
    if matches!(
        res,
        crate::strategy::arcus_rh_turnover::CancelRpcOutcome::Accepted202
            | crate::strategy::arcus_rh_turnover::CancelRpcOutcome::GatewayTerminal { .. }
    ) {
        trace.set_venue_ack(clock.now_monotonic_ns());
    }
    gateway.record_stage_trace(&trace);
    res
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn dispatch_arcus_alo<C: aleph_domain::Clock + 'static>(
    ws_first: bool,
    gateway: &mut crate::runtime::live_gateway::LiveVenueGateway<C>,
    api: &dyn venues::CanaryVenueApi,
    journaled: aleph_exec::JournaledIntent,
    side: crate::strategy::arcus_rh_turnover::OrderSide,
    qty: Decimal,
    price: Decimal,
    is_reducing: bool,
    client_id: &str,
    t_dec: aleph_domain::MonotonicNs,
    clock: &C,
) -> (aleph_exec::DispatchedOrder, Result<venues::ArcusPlaceSnap>) {
    if ws_first && api.arcus_gateway_components().is_some() {
        let oms_side = match side {
            crate::strategy::arcus_rh_turnover::OrderSide::Buy => aleph_exec::OmsSide::Buy,
            crate::strategy::arcus_rh_turnover::OrderSide::Sell => aleph_exec::OmsSide::Sell,
        };
        let (d, r) = crate::runtime::arcus_gateway::dispatch_arcus_alo_via_gateway(
            gateway,
            journaled,
            api.arcus_market_id(),
            oms_side,
            qty,
            price,
            is_reducing,
            client_id,
            clock,
        )
        .await;
        return (
            d,
            r.map(|g| venues::ArcusPlaceSnap {
                http_status: g.http_status,
                status: g.status,
                order_id: g.order_id,
                rejection_reason: g.rejection_reason,
            }),
        );
    }
    let mut trace = aleph_domain::LatencyTrace::new();
    trace.set_strategy_decision(t_dec);
    trace.set_risk_admitted(t_dec);
    crate::runtime::live_dispatch::dispatch_journaled_with_transport_outcome_async(
        journaled,
        Some(gateway),
        &mut trace,
        clock,
        api.arcus_place_alo(side, qty, price, is_reducing, client_id),
    )
    .await
}
