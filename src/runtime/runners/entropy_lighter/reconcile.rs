use super::FlattenOutcome;
use super::venues::{LiveHandles, parse_hl_market_position};
use crate::exchanges::hyperliquid;
use crate::exchanges::lighter::trading::LighterTrading;
use anyhow::{Context, Result, bail};
use rust_decimal::Decimal;
use std::collections::HashMap;

const HL_RESTING_RECONCILE_MAX_ATTEMPTS: usize = 6;
const HL_RESTING_RECONCILE_BASE_MS: u64 = 100;

#[derive(Debug)]
pub(crate) enum LegDispatchError {
    PreSubmit(anyhow::Error),
    Uncertain(anyhow::Error),
}

pub(crate) fn settle_dispatched_leg_outcome<T>(
    dispatched: aleph_exec::DispatchedOrder,
    outcome: std::result::Result<T, LegDispatchError>,
    active_reservations: &mut HashMap<String, aleph_exec::DispatchedOrder>,
) -> Result<T> {
    match outcome {
        Ok(val) => {
            let _ = dispatched.release_terminal("live_leg_terminal");
            Ok(val)
        }
        Err(LegDispatchError::PreSubmit(err)) => {
            let _ = dispatched.release_terminal("pre_submit_not_sent");
            Err(err)
        }
        Err(LegDispatchError::Uncertain(err)) => {
            let cid = dispatched.client_id.clone();
            if let Some(mut prior) = active_reservations.insert(cid.clone(), dispatched) {
                tracing::error!(
                    client_id = cid,
                    "duplicate uncertain DispatchedOrder replaced prior reservation handle"
                );
                let _ = prior.disarm_guard();
            }
            Err(err)
        }
    }
}

pub(crate) fn release_all_verified_reservations(
    active_reservations: &mut HashMap<String, aleph_exec::DispatchedOrder>,
    reason: &str,
) {
    for (_, disp) in active_reservations.drain() {
        let _ = disp.release_terminal(reason);
    }
}

pub(crate) async fn disarm_and_cancel_venues(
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

pub(crate) fn verify_shutdown_venue_state(
    hl_open_res: Result<usize>,
    lt_open_res: Result<usize>,
    hl_pos_res: Result<Decimal>,
    lt_pos_res: Result<Decimal>,
    outcome: &mut FlattenOutcome,
) -> Option<(Decimal, Decimal)> {
    let flat_tol = Decimal::new(1, 4);
    match hl_open_res {
        Ok(n) => outcome.unresolved_venue_open_orders += n,
        Err(err) => {
            tracing::error!(error = %err, "failed to verify Hyperliquid open orders on shutdown");
            outcome.venue_verify_errors += 1;
        }
    }
    match lt_open_res {
        Ok(n) => outcome.unresolved_venue_open_orders += n,
        Err(err) => {
            tracing::error!(error = %err, "failed to verify Lighter active orders on shutdown");
            outcome.venue_verify_errors += 1;
        }
    }
    match (hl_pos_res, lt_pos_res) {
        (Ok(inv_e), Ok(inv_l)) => {
            if inv_e.abs() > flat_tol
                || inv_l.abs() > flat_tol
                || outcome.unresolved_venue_open_orders > 0
            {
                outcome.residual_non_flat = true;
            }
            Some((inv_e, inv_l))
        }
        (hl_err, lt_err) => {
            if let Err(err) = hl_err {
                tracing::error!(error = %err, "failed to verify Hyperliquid position on shutdown");
            }
            if let Err(err) = lt_err {
                tracing::error!(error = %err, "failed to verify Lighter position on shutdown");
            }
            outcome.venue_verify_errors += 1;
            outcome.residual_non_flat = true;
            None
        }
    }
}

pub(crate) fn verify_hl_resting_cancel_terminal_with_watermark(
    identity: &crate::live_hedge::IocIdentity<'_>,
    resting_oid: u64,
    before_pos: Decimal,
    lookup: &hyperliquid::OrderLookup,
    open_orders: &[hyperliquid::OpenOrder],
    dex_state: &hyperliquid::AccountState,
    coin: &str,
) -> Result<Option<Decimal>> {
    if open_orders
        .iter()
        .any(|o| o.cloid.as_deref() == Some(identity.cloid) || o.oid == resting_oid)
    {
        return Ok(None);
    }
    let located = match lookup {
        hyperliquid::OrderLookup::Found(loc) => loc,
        hyperliquid::OrderLookup::Unknown => return Ok(None),
    };
    let (at_ms, filled) = match crate::live_hedge::classify_lookup(identity, located)? {
        crate::live_hedge::LookupOutcome::Terminal { at_ms, filled } => (at_ms, filled),
        crate::live_hedge::LookupOutcome::Open { .. } => return Ok(None),
    };
    let after_pos = parse_hl_market_position(dex_state, coin)?;
    crate::live_hedge::account_confirmed_fill(
        identity.is_buy,
        before_pos,
        identity.size,
        at_ms,
        filled,
        after_pos,
        dex_state.time,
    )
}

pub(crate) async fn reconcile_hl_resting_cancel_with_watermark(
    handles: &LiveHandles,
    identity: &crate::live_hedge::IocIdentity<'_>,
    resting_oid: u64,
    before_pos: Decimal,
    cancel_res: Result<Vec<hyperliquid::ExecutionStatus>>,
) -> Result<Decimal> {
    let cancel_err = cancel_res.err().map(|e| format!("{e:#}"));
    let client_id = identity.cloid;
    for attempt in 0..HL_RESTING_RECONCILE_MAX_ATTEMPTS {
        let round = tokio::try_join!(
            handles
                .hl_info
                .order_by_client_id(&handles.hl_account, client_id),
            handles
                .hl_info
                .open_orders_for_dex(&handles.hl_account, &handles.cfg.hl_dex),
            handles
                .hl_info
                .account_state_for_dex(&handles.hl_account, &handles.cfg.hl_dex),
        );
        match round {
            Ok((lookup, open_orders, dex_state)) => {
                if let Some(confirmed) = verify_hl_resting_cancel_terminal_with_watermark(
                    identity,
                    resting_oid,
                    before_pos,
                    &lookup,
                    &open_orders,
                    &dex_state,
                    &handles.hl_market.asset.name,
                )? {
                    return Ok(confirmed);
                }
            }
            Err(err) if attempt + 1 >= HL_RESTING_RECONCILE_MAX_ATTEMPTS => {
                return match cancel_err {
                    Some(ce) => Err(err).context(format!(
                        "HL resting cancel ({ce}) + watermark reconcile failed for {client_id} (oid={resting_oid})"
                    )),
                    None => Err(err).context(format!(
                        "HL resting watermark reconcile failed for {client_id} (oid={resting_oid})"
                    )),
                };
            }
            Err(_) => {}
        }
        if attempt + 1 < HL_RESTING_RECONCILE_MAX_ATTEMPTS {
            let shift = u32::try_from(attempt.min(5)).unwrap_or(5);
            let delay_ms = HL_RESTING_RECONCILE_BASE_MS.saturating_mul(1_u64 << shift);
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
        }
    }
    match cancel_err {
        Some(err) => bail!(
            "HL resting cancel failed ({err}) and watermark reconciliation did not confirm terminal fill for {client_id} (oid={resting_oid})"
        ),
        None => bail!(
            "HL resting order {client_id} (oid={resting_oid}) remained open or lacked clearinghouse fill watermark confirmation"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exchanges::hyperliquid::{
        AssetPosition, LocatedOrder, MarginSummary, OpenOrder, OrderLookup, Position,
    };

    fn d(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    fn acct_state(time: u64, coin: &str, szi: &str) -> hyperliquid::AccountState {
        hyperliquid::AccountState {
            margin_summary: MarginSummary {
                account_value: "1000".into(),
                total_ntl_pos: "0".into(),
                total_margin_used: "0".into(),
            },
            asset_positions: vec![AssetPosition {
                position: Position {
                    coin: coin.into(),
                    szi: szi.into(),
                    entry_px: Some("100.0".into()),
                    unrealized_pnl: "0".into(),
                    liquidation_px: None,
                },
            }],
            withdrawable: "1000".into(),
            time,
        }
    }

    #[test]
    fn hl_resting_cancel_requires_verified_terminal_lookup_and_account_watermark() {
        let ord = |sz: &str| OpenOrder {
            coin: "xyz:NVDA".into(),
            side: "B".into(),
            limit_px: "100.0".into(),
            sz: sz.into(),
            oid: 42,
            timestamp: 10_000,
            cloid: Some("el-1".into()),
            original_size: Some("2.0".into()),
        };
        let mk = |st: &str, sz: &str, ts: u64| {
            OrderLookup::Found(LocatedOrder {
                order: ord(sz),
                status: st.into(),
                status_timestamp: ts,
            })
        };
        let ident = crate::live_hedge::IocIdentity {
            cloid: "el-1",
            coin: "xyz:NVDA",
            is_buy: true,
            size: d("2.0"),
            limit_price: d("100.0"),
            sent_at_ms: 10_000,
        };
        assert_eq!(
            verify_hl_resting_cancel_terminal_with_watermark(
                &ident,
                42,
                d("0.0"),
                &OrderLookup::Unknown,
                &[],
                &acct_state(10_010, "xyz:NVDA", "0.0"),
                "xyz:NVDA",
            )
            .unwrap(),
            None
        );
        assert_eq!(
            verify_hl_resting_cancel_terminal_with_watermark(
                &ident,
                42,
                d("0.0"),
                &mk("canceled", "1.5", 10_005),
                &[ord("1.5")],
                &acct_state(10_010, "xyz:NVDA", "0.5"),
                "xyz:NVDA",
            )
            .unwrap(),
            None
        );
        assert_eq!(
            verify_hl_resting_cancel_terminal_with_watermark(
                &ident,
                42,
                d("0.0"),
                &mk("canceled", "1.5", 10_005),
                &[],
                &acct_state(10_004, "xyz:NVDA", "0.5"),
                "xyz:NVDA",
            )
            .unwrap(),
            None
        );
        assert_eq!(
            verify_hl_resting_cancel_terminal_with_watermark(
                &ident,
                42,
                d("0.0"),
                &mk("canceled", "1.5", 10_005),
                &[],
                &acct_state(10_005, "xyz:NVDA", "0.0"),
                "xyz:NVDA",
            )
            .unwrap(),
            None
        );
        assert_eq!(
            verify_hl_resting_cancel_terminal_with_watermark(
                &ident,
                42,
                d("0.0"),
                &mk("canceled", "1.5", 10_005),
                &[],
                &acct_state(10_005, "xyz:NVDA", "0.5"),
                "xyz:NVDA",
            )
            .unwrap(),
            Some(d("0.5"))
        );
    }

    #[test]
    fn settle_dispatched_leg_outcome_retains_uncertain_and_releases_pre_submit() {
        use crate::execution::PreTradeRiskPipeline;
        use crate::execution::journal::ExecutionJournal;
        use crate::execution::types::JournalNs;
        use crate::runtime::live_dispatch::{
            RelativeMonotonicClock, TypestateDraftParams, build_and_reserve_intent,
        };
        use aleph_domain::{
            Bps, Clock, LatencyTrace, PriceTicks, SizeLots, SystemClock, VenueId, VenueMarketId,
        };
        use aleph_exec::{ExecutionIntentKind, ExposureReservationLedger, OmsSide, OmsTimeInForce};
        use std::sync::Arc;

        let sys_clock = SystemClock;
        let clock = RelativeMonotonicClock::new(&sys_clock, sys_clock.now_monotonic_ns().0);
        let mut risk = PreTradeRiskPipeline::new(1_000.0).unwrap();
        let ledger = Arc::new(ExposureReservationLedger::new(SizeLots::new(1_000)));
        let jpath =
            std::env::temp_dir().join(format!("aleph-el-res-{}.jsonl", uuid::Uuid::new_v4()));
        let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();

        let mk_disp = |cid: &str, r: &mut PreTradeRiskPipeline, j: &mut ExecutionJournal| {
            let res = build_and_reserve_intent(
                TypestateDraftParams {
                    client_id: cid.into(),
                    venue_id: VenueId::HYPERLIQUID,
                    market_id: VenueMarketId(7),
                    side: OmsSide::Buy,
                    time_in_force: OmsTimeInForce::Ioc,
                    reduce_only: false,
                    price_ticks: PriceTicks::new(10_000),
                    lots: SizeLots::new(10),
                    tick_size: d("0.01"),
                    lot_size: d("0.1"),
                    slippage_bps: Bps::ZERO,
                    intent_kind: ExecutionIntentKind::RiskIncreasingEntry,
                    projected_exposure_usd: 100.0,
                    daily_loss_breached: false,
                    dms_valid: true,
                    rate_budget_allowed: true,
                    trace: LatencyTrace::new(),
                },
                r,
                &ledger,
                &clock,
            )
            .unwrap();
            let j_int = res
                .journal_with_kind(
                    j,
                    "entropy",
                    JournalNs(1_000_000_000),
                    Some("sequential_ioc"),
                )
                .unwrap();
            j_int.into_dispatched(clock.now_monotonic_ns())
        };

        let mut active: HashMap<String, aleph_exec::DispatchedOrder> = HashMap::new();
        let pre_disp = mk_disp("el-pre", &mut risk, &mut journal);
        assert_eq!(ledger.reserved_lots(), SizeLots::new(10));
        assert!(
            settle_dispatched_leg_outcome::<()>(
                pre_disp,
                Err(LegDispatchError::PreSubmit(anyhow::anyhow!("pos read err"))),
                &mut active
            )
            .is_err()
        );
        assert_eq!(ledger.reserved_lots(), SizeLots::ZERO);
        assert!(active.is_empty());

        let unc_disp = mk_disp("el-unc", &mut risk, &mut journal);
        assert_eq!(ledger.reserved_lots(), SizeLots::new(10));
        assert!(
            settle_dispatched_leg_outcome::<()>(
                unc_disp,
                Err(LegDispatchError::Uncertain(anyhow::anyhow!("timeout"))),
                &mut active
            )
            .is_err()
        );
        assert_eq!(ledger.reserved_lots(), SizeLots::new(10));
        assert!(active.contains_key("el-unc"));

        release_all_verified_reservations(&mut active, "shutdown_venues_verified");
        assert!(active.is_empty());
        assert_eq!(ledger.reserved_lots(), SizeLots::ZERO);
        let _ = std::fs::remove_file(&jpath);
    }
}
