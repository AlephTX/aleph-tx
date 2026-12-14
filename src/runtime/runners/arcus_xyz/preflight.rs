use super::risk::{account_locks, account_scopes};
use super::{load_config, parse_networks, read_env, resolve_hl_trading_account};
use crate::exchanges::arcus::{
    self, Account as ArcusAccount, ArcusInfo, ArcusSigner, ArcusTrading, Market as ArcusMarket,
    Network as ArcusNetwork,
};
use crate::exchanges::hyperliquid::{
    self, HyperliquidInfo, HyperliquidSigner, HyperliquidTrading, HyperliquidWsExecSession,
    Network as HlNetwork, PerpMarket, SharedNoncePool, aggregate_multi_dex_equity,
    aggregate_multi_dex_margin_used,
};
use crate::runtime::app_harness::{PreflightReport, ProcessLockGuard};
pub(crate) use crate::runtime::runners::common_preflight::latency_stats_ms;
use crate::runtime::runners::common_preflight::{
    ensure_clock_skew_within_ms, ensure_venue_flat_start, validate_arcus_market_preflight,
};
use crate::runtime::runners::entropy_lighter::ws_state::SharedHlPrivateWs;
use crate::strategy::arcus_xyz_basis::{
    ArcusBookSnapshot, ArcusXyzBasisConfig, BasisJournal, evaluate_arcus_xyz_topology_check,
    parse_hl_market_position, validate_hl_market_preflight,
};
use crate::strategy::tail_risk::VenueMarginSnapshot;
use crate::venues::{CapabilityAssetScope, audited_execution_capabilities};
use aleph_domain::Clock;
use anyhow::{Context, Result, ensure};
use ed25519_dalek::SigningKey;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;

pub(crate) fn to_arcus_snapshot(book: &arcus::Book, receipt_ms: u64) -> Result<ArcusBookSnapshot> {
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

pub fn run_check<C: Clock>(config_path: &Path, clock: &C) -> Result<()> {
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
    let check_now_ms = clock.now_unix_ms();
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
            "topology_peg_inputs": "synthetic_offline",
            "live_peg_sources_enabled": cfg.live_peg_sources_enabled,
            "live_peg_coverage": if cfg.live_peg_sources_enabled { "not_probed_offline" } else { "unavailable" },
        }))?
    );
    Ok(())
}

pub async fn run_probe_public<C: Clock>(
    samples: usize,
    arcus_symbol: &str,
    hl_dex: &str,
    hl_coin: &str,
    clock: &C,
) -> Result<()> {
    let arc_info = ArcusInfo::new(ArcusNetwork::Mainnet)?;
    let hl_info = HyperliquidInfo::new(HlNetwork::Mainnet)?;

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
        let t0 = clock.now_monotonic_ns().0;
        last_arc = Some(arc_info.bbo(&arc_market.market_display_name).await?);
        arc_rtts.push(clock.now_monotonic_ns().0.saturating_sub(t0) as f64 / 1_000_000.0);

        let t1 = clock.now_monotonic_ns().0;
        last_hl = Some(hl_info.l2_book(hl_coin).await?);
        hl_rtts.push(clock.now_monotonic_ns().0.saturating_sub(t1) as f64 / 1_000_000.0);
    }

    let arc = last_arc.context("no Arcus sample")?;
    let hl = last_hl.context("no HL sample")?;
    let arc_snap = to_arcus_snapshot(&arc, clock.now_unix_ms())?;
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

pub struct LiveHandles {
    pub(crate) scopes: [String; 2],
    pub(crate) _account_locks: Vec<ProcessLockGuard>,
    pub(crate) arc_account: ArcusAccount,
    pub(crate) arc_account_index: u8,
    pub(crate) arc_info: ArcusInfo,
    pub(crate) arc_trading: ArcusTrading,
    pub(crate) arc_market: ArcusMarket,
    pub(crate) hl_account: String,
    pub(crate) hl_using_vault: bool,
    pub(crate) hl_info: HyperliquidInfo,
    pub(crate) hl_trading: HyperliquidTrading,
    pub(crate) hl_ws_exec: Option<Arc<AsyncMutex<HyperliquidWsExecSession>>>,
    pub(crate) hl_private_ws: Option<SharedHlPrivateWs>,
    pub(crate) hl_market: PerpMarket,
    pub(crate) inv_arc: Decimal,
    pub(crate) inv_xyz: Decimal,
    pub(crate) hl_equity: Decimal,
    /// Arcus `/v1/account` equity, kept separate from HL equity for the dynamic notional cap.
    pub(crate) arc_equity: Decimal,
    pub(crate) preflight_margins: [VenueMarginSnapshot; 2],
}

pub async fn load_and_preflight<C: Clock>(
    cfg: &ArcusXyzBasisConfig,
    env_path: &Path,
    live: bool,
    clock: &C,
) -> Result<LiveHandles> {
    let mut report = PreflightReport::new(
        "arcus_xyz",
        cfg.network.clone(),
        if live { "canary" } else { "preflight" },
    );
    BasisJournal::check_clean_restart(&cfg.journal_path)?;
    report.push("journal_restart", true, "clean");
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
    report.push("credentials", true, "arcus + hl credentials loaded");

    let (arc_net, hl_net) = parse_networks(&cfg.network)?;
    let arc_account = ArcusAccount::new(arc_addr, arc_idx)?;
    let scopes = account_scopes(&cfg.network, arc_addr, arc_idx, &hl_account);
    let locks = if live {
        account_locks(&scopes)?
    } else {
        Vec::new()
    };
    report.push(
        "account_locks",
        true,
        if live { "acquired" } else { "skipped_readonly" },
    );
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
    let hl_ws_exec = if live {
        match HyperliquidWsExecSession::spawn(hl_net) {
            Ok(mut ws) => {
                let connected = ws.wait_connected(Duration::from_secs(3)).await;
                tracing::info!(
                    connected,
                    ws_url = ws.ws_url(),
                    "arcus_xyz HL WS execution session initialized"
                );
                Some(Arc::new(AsyncMutex::new(ws)))
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "arcus_xyz HL WS execution spawn failed; continuing with HTTP /exchange"
                );
                None
            }
        }
    } else {
        None
    };

    let hl_private_ws =
        maybe_spawn_hl_private_ws(live, hl_net, &hl_account, cfg, &cfg.hl_coin).await;

    let arc_markets = arc_info.markets().await?;
    let arc_market = arc_markets
        .into_iter()
        .find(|m| {
            m.market_display_name
                .eq_ignore_ascii_case(&cfg.arcus_symbol)
        })
        .with_context(|| format!("unknown Arcus market {}", cfg.arcus_symbol))?;
    validate_arcus_market_preflight(&arc_market, cfg.clip_usd, None, None)?;
    crate::strategy::arcus_xyz_basis::ArcusLegPnlTracker::require_usd_quote(
        &arc_market.quote_asset,
    )?;
    let hl_markets = hl_info
        .perpetual_markets((!cfg.hl_dex.is_empty()).then_some(cfg.hl_dex.as_str()))
        .await?;
    let hl_market = hl_markets
        .into_iter()
        .find(|m| m.asset.name == cfg.hl_coin)
        .with_context(|| format!("unknown HL market {}", cfg.hl_coin))?;
    validate_hl_market_preflight(&hl_market, cfg)?;
    report.push("markets", true, "arcus + hl market metadata verified");

    let (arc_open, hl_open, arc_positions, arc_summary, core_state, dex_state) = tokio::try_join!(
        arc_info.complete_market_open_orders(&arc_account, arc_market.market_id, 1000),
        hl_info.open_orders_for_dex(&hl_account, &cfg.hl_dex),
        arc_info.positions(&arc_account),
        arc_info.account(&arc_account),
        hl_info.account_state(&hl_account),
        hl_info.account_state_for_dex(&hl_account, &cfg.hl_dex),
    )?;
    let (arc_target_open, hl_target_open, arc_foreign_open, hl_foreign_open) =
        count_scoped_open_orders(&arc_open, arc_market.market_id, &hl_open, &cfg.hl_coin);
    if arc_foreign_open > 0 || hl_foreign_open > 0 {
        tracing::info!(
            arc_market_id = arc_market.market_id,
            hl_coin = %cfg.hl_coin,
            arc_foreign_open,
            hl_foreign_open,
            "ignoring open orders on foreign markets during symbol-scoped preflight"
        );
    }
    ensure!(
        arc_target_open == 0 && hl_target_open == 0,
        "refusing startup with open orders on Arcus market {} ({}) or HL coin {} ({})",
        arc_market.market_id,
        arc_target_open,
        cfg.hl_coin,
        hl_target_open
    );
    report.push("open_orders", true, "0 open orders");
    let inv_arc = arc_positions
        .get(&arc_market.market_id)
        .map(|p| p.size)
        .unwrap_or(Decimal::ZERO);
    let inv_xyz = parse_hl_market_position(&dex_state, &cfg.hl_coin)?;
    let hl_equity = aggregate_multi_dex_equity(&core_state, &[(&cfg.hl_dex, &dex_state)])?;

    validate_flat_start(inv_arc, inv_xyz)?;
    report.push("flat_start", true, "both venues flat");
    ensure_account_time(cfg, clock.now_unix_ms(), core_state.time, dex_state.time)?;
    report.push("account_time", true, "fresh");
    tracing::info!("{}", report.summary_line());

    let arc_used = (arc_summary.equity - arc_summary.free_collateral).max(Decimal::ZERO);
    let hl_used = aggregate_multi_dex_margin_used(&core_state, &[(&cfg.hl_dex, &dex_state)])?;
    Ok(LiveHandles {
        preflight_margins: [
            crate::strategy::arcus_xyz_basis::arcus_margin_snapshot(
                arc_summary.equity.to_f64().context("Arcus equity")?,
                arc_used.to_f64().context("Arcus margin")?,
                None,
            ),
            crate::strategy::arcus_xyz_basis::hl_margin_snapshot(
                hl_equity.to_f64().context("HL equity")?,
                hl_used.to_f64().context("HL margin")?,
                None,
            ),
        ],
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
        hl_ws_exec,
        hl_private_ws,
        hl_market,
        inv_arc,
        inv_xyz,
        hl_equity,
        arc_equity: arc_summary.equity,
    })
}

pub(crate) async fn run_canary_preflight<C: Clock>(
    config_path: &Path,
    env_path: &Path,
    clock: &C,
) -> Result<()> {
    let cfg = load_config(config_path)?;
    let handles = load_and_preflight(&cfg, env_path, false, clock).await?;
    super::risk::HardCapPolicy::check_profile(&cfg)?;
    let (basis, _) = super::risk::EquityBasis::read(&cfg, &handles.scopes, handles.hl_equity)?;
    let equity = basis.equity(handles.hl_equity, Decimal::ZERO)?.0;
    let observed_ms = clock.now_unix_ms();
    super::risk::PersistentHaltGate::open(Some(super::effective_halt_state_path(&cfg)))?
        .can_resume(observed_ms as i64)
        .map_err(anyhow::Error::msg)?;
    crate::daily_loss::DailyLossGuard::check_startup(
        &cfg.daily_loss_state_path,
        cfg.daily_loss_limit_pct,
        equity,
        crate::daily_loss::utc_day_from_ms(observed_ms),
    )?;
    let pegs = super::pegs::probe_once(
        cfg.live_peg_sources_enabled,
        cfg.tail_risk.max_future_skew_ms,
        clock,
    )
    .await?;
    let now_ms = clock.now_unix_ms();
    let risk = pegs.assess(now_ms, &handles.preflight_margins, &cfg.tail_risk)?;
    ensure_preflight_tail_risk(&risk)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "preflight": "OK",
            "live_peg_sources_enabled": cfg.live_peg_sources_enabled,
            "live_peg_coverage": pegs.coverage(now_ms, &cfg.tail_risk),
            "tail_risk_action": risk.action,
            "entry_block_reasons": risk.reasons,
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

pub(crate) fn ensure_preflight_tail_risk(
    risk: &crate::strategy::tail_risk::TailRiskAssessment,
) -> Result<()> {
    ensure!(
        risk.action != crate::strategy::tail_risk::TailRiskAction::HaltAndFlatten,
        "preflight tail-risk halt active: {:?}",
        risk.reasons
    );
    Ok(())
}

/// Count open orders belonging to `(arc_market_id, hl_coin)` vs foreign markets/coins.
pub(crate) fn count_scoped_open_orders(
    arc_open: &[crate::exchanges::arcus::Order],
    arc_market_id: u16,
    hl_open: &[crate::exchanges::hyperliquid::OpenOrder],
    hl_coin: &str,
) -> (usize, usize, usize, usize) {
    let arc_target = arc_open
        .iter()
        .filter(|o| o.market_id == arc_market_id)
        .count();
    let arc_foreign = arc_open.len().saturating_sub(arc_target);
    let hl_target = hl_open.iter().filter(|o| o.coin == hl_coin).count();
    let hl_foreign = hl_open.len().saturating_sub(hl_target);
    (arc_target, hl_target, arc_foreign, hl_foreign)
}

pub(crate) fn validate_flat_start(arc: Decimal, hl: Decimal) -> Result<()> {
    ensure_venue_flat_start("Arcus", "configured", 0, arc, Decimal::ZERO)
        .and_then(|()| ensure_venue_flat_start("Hyperliquid", "configured", 0, hl, Decimal::ZERO))
        .context(
            "normal startup requires both configured markets flat; reconcile existing exposure",
        )
}

pub(crate) fn ensure_account_time(
    cfg: &ArcusXyzBasisConfig,
    now: u64,
    core: u64,
    dex: u64,
) -> Result<()> {
    for ts in [core, dex] {
        let max_skew_ms = if ts >= now {
            cfg.max_venue_clock_skew_ms
        } else {
            cfg.max_hl_book_age_ms
                .saturating_add(cfg.max_venue_clock_skew_ms)
        };
        ensure_clock_skew_within_ms("Hyperliquid", now, ts, max_skew_ms)
            .context("stale or invalid HL account valuation")?;
    }
    Ok(())
}

pub(super) async fn maybe_spawn_hl_private_ws(
    live: bool,
    hl_net: HlNetwork,
    hl_account: &str,
    cfg: &ArcusXyzBasisConfig,
    target_coin: &str,
) -> Option<SharedHlPrivateWs> {
    if !live || cfg.oneleg_recovery.hl_leg1_passive_wait_ms == 0 {
        return None;
    }
    match SharedHlPrivateWs::spawn(hl_net, hl_account, &cfg.hl_dex, target_coin) {
        Ok(ws) => {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while !ws.is_ready() && tokio::time::Instant::now() < deadline {
                let notified = ws.notified();
                let _ = tokio::time::timeout(Duration::from_millis(100), notified).await;
            }
            tracing::info!(
                ready = ws.is_ready(),
                hl_dex = %cfg.hl_dex,
                hl_coin = %target_coin,
                "arcus_xyz HL private WS initialized for passive ALO Leg-1"
            );
            Some(ws)
        }
        Err(err) => {
            tracing::warn!(
                error = %err,
                "arcus_xyz HL private WS spawn failed; passive ALO will fall back to REST poll"
            );
            None
        }
    }
}
