use super::corporate_actions::{CorporateActionTracker, corporate_action_http_client};
use super::shadow_state::{
    ShadowLivePollOutcome, ShadowReadOnlyAccounts, ShadowRunnerState,
    reconcile_shadow_positions_from_readings, resolve_shadow_readonly_accounts,
};
use super::venues::ShmBookFeed;
use super::{load_config, parse_networks};
use crate::exchanges::arcus::ArcusInfo;
use crate::exchanges::hyperliquid::HyperliquidInfo;
use crate::runtime::app_harness::{
    ShutdownLatch, await_shutdown_signal, lock_current_memory, pin_current_thread_core,
};
use crate::strategy::arcus_xyz_basis::{
    BasisAction, parse_hl_market_position, validate_hl_market_preflight,
};
use aleph_domain::Clock;
use anyhow::{Context, Result};
use rust_decimal::Decimal;
use serde_json::json;
use std::path::Path;
use std::time::Duration;

pub(crate) async fn poll_and_reconcile_shadow_live_positions(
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

pub async fn run_shadow<C: Clock>(
    config_path: &Path,
    duration_secs: u64,
    env_path: Option<&Path>,
    clock: &C,
) -> Result<()> {
    let pin_core = std::env::var("ALEPH_PIN_CORE")
        .ok()
        .and_then(|v| v.parse::<usize>().ok());
    if let Err(err) = pin_current_thread_core(pin_core) {
        tracing::warn!(error = %err, "core affinity pinning skipped in shadow runner");
    }
    if let Err(err) = lock_current_memory() {
        tracing::warn!(error = %err, "mlockall(MCL_CURRENT) skipped in shadow runner");
    }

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
    let startup_ms = i64::try_from(clock.now_unix_ms()).unwrap_or(i64::MAX);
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
    let shadow_lease_verified = !cfg.require_arcus_cancel_lease;
    let started_ns = clock.now_monotonic_ns().0;
    let deadline_ns = (duration_secs > 0)
        .then(|| started_ns.saturating_add(duration_secs.saturating_mul(1_000_000_000)));
    let mut polls = 0_u64;
    let mut last_reconcile_status = if readonly_accounts.is_some() {
        "pending"
    } else {
        "unconfigured"
    }
    .to_string();

    let latch = ShutdownLatch::new();
    let shutdown_notify = std::sync::Arc::new(tokio::sync::Notify::new());
    {
        let latch_clone = latch.clone();
        let notify_clone = std::sync::Arc::clone(&shutdown_notify);
        let shutdown_sig = await_shutdown_signal()?;
        tokio::spawn(async move {
            let _ = shutdown_sig.await;
            latch_clone.trigger();
            notify_clone.notify_waiters();
        });
    }

    while !latch.is_triggered() {
        let now_ms = clock.now_unix_ms();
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
                        (r, clock.now_unix_ms())
                    },
                    async {
                        let r = hl_info.l2_book(&cfg.hl_coin).await;
                        (r, clock.now_unix_ms())
                    },
                );
                let arc_rx_ms = arc_rx_res;
                let hl_rx_ms = hl_rx_res;
                (
                    arc_res.and_then(|b| super::preflight::to_arcus_snapshot(&b, arc_rx_ms)),
                    arc_rx_ms,
                    hl_res,
                    hl_rx_ms,
                )
            };
        let eval_now_ms = clock.now_unix_ms();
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
        if deadline_ns.is_some_and(|d| clock.now_monotonic_ns().0 >= d) {
            break;
        }
        tokio::select! {
            biased;
            _ = shutdown_notify.notified() => break,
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
