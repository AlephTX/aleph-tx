use super::*;
use crate::exchanges::hyperliquid::{
    AssetPosition, LocatedOrder, MarginSummary, OpenOrder, OrderLookup, Position,
};
use crate::exchanges::lighter::trading::{OrderDetail, PositionEvidence};
use crate::execution::PreTradeRiskPipeline;
use crate::execution::journal::ExecutionJournal;
use crate::execution::types::JournalNs;
use crate::runtime::live_dispatch::{
    RelativeMonotonicClock, TypestateDraftParams, build_and_reserve_intent,
};
use aleph_domain::{Bps, Clock, LatencyTrace, PriceTicks, SizeLots, SystemClock, VenueMarketId};
use aleph_exec::{ExecutionIntentKind, ExposureReservationLedger, OmsSide, OmsTimeInForce};
use std::sync::Arc;
use std::time::Instant;

pub(super) fn d(s: &str) -> Decimal {
    s.parse().unwrap()
}

pub(super) fn acct_state(time: u64, coin: &str, szi: &str) -> hyperliquid::AccountState {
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

fn lt_pos(pos: &str, tx_time: Option<u64>) -> PositionEvidence {
    let now = Instant::now();
    PositionEvidence {
        account_index: 7,
        market_id: 4095,
        position: d(pos),
        transaction_time: tx_time,
        requested_at: now,
        received_at: now,
    }
}

fn lt_hist(coi: i64, status: &str, filled: &str, tx_time: u64) -> HistoricalOrder {
    HistoricalOrder {
        client_order_index: coi,
        market_index: 4095,
        owner_account_index: 7,
        status: status.into(),
        filled_base_amount: d(filled),
        filled_quote_amount: None,
        transaction_time: tx_time,
    }
}

pub(super) fn lt_active(coi: i64) -> OrderDetail {
    OrderDetail {
        order_index: coi,
        client_order_index: coi,
        order_id: coi.to_string(),
        market_index: 4095,
        owner_account_index: 7,
        initial_base_amount: "1.0".into(),
        price: "100.0".into(),
        nonce: 1,
        remaining_base_amount: "1.0".into(),
        is_ask: false,
        base_size: 100,
        base_price: 1000,
        filled_base_amount: "0".into(),
        filled_quote_amount: "0".into(),
        side: "buy".into(),
        order_type: "limit".into(),
        time_in_force: "ioc".into(),
        reduce_only: false,
        trigger_price: "0".into(),
        order_expiry: 0,
        status: "open".into(),
        trigger_status: "na".into(),
        block_height: 1,
        timestamp: 10_000,
        created_at: 10_000,
        updated_at: 10_000,
    }
}

pub(super) fn mk_disp(
    cid: &str,
    leg: SequentialLeg,
    lots: u64,
    r: &mut PreTradeRiskPipeline,
    j: &mut ExecutionJournal,
    ledger: &Arc<ExposureReservationLedger>,
    clock: &RelativeMonotonicClock<'_, SystemClock>,
) -> aleph_exec::DispatchedOrder {
    let res = build_and_reserve_intent(
        TypestateDraftParams {
            client_id: cid.into(),
            venue_id: leg.venue_id(),
            market_id: VenueMarketId(7),
            side: OmsSide::Buy,
            time_in_force: OmsTimeInForce::Ioc,
            reduce_only: false,
            price_ticks: PriceTicks::new(10_000),
            lots: SizeLots::new(lots),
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
        ledger,
        clock,
    )
    .unwrap();
    res.journal_with_kind(
        j,
        leg.as_str(),
        JournalNs(1_000_000_000),
        Some("sequential_ioc"),
    )
    .unwrap()
    .into_dispatched(clock.now_monotonic_ns())
}

pub(super) fn mk_meta(
    cid: &str,
    leg: SequentialLeg,
    qty: &str,
    before_pos: &str,
    hl_oid: Option<u64>,
    lighter_coi: Option<i64>,
) -> TrackedOrderMeta {
    TrackedOrderMeta {
        leg,
        client_id: cid.into(),
        is_buy: true,
        qty: d(qty),
        limit_price: d("100.0"),
        sent_at_ms: 10_000,
        before_pos: d(before_pos),
        hl_oid,
        lighter_coi,
        expires_after_ms: None,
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
            Some(42),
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
            Some(42),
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
            Some(42),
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
            Some(42),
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
            Some(42),
            d("0.0"),
            &mk("canceled", "1.5", 10_005),
            &[],
            &acct_state(10_005, "xyz:NVDA", "0.5"),
            "xyz:NVDA",
        )
        .unwrap(),
        Some(d("0.5"))
    );
    assert!(
        verify_hl_resting_cancel_terminal_with_watermark(
            &ident,
            Some(43),
            d("0.0"),
            &mk("canceled", "1.5", 10_005),
            &[],
            &acct_state(10_005, "xyz:NVDA", "0.5"),
            "xyz:NVDA",
        )
        .is_err()
    );
}

#[test]
fn lighter_terminal_verifier_requires_authoritative_history_and_position_watermark() {
    assert_eq!(
        verify_lighter_order_terminal_with_watermark(
            123,
            true,
            d("1.0"),
            d("1.0"),
            &[],
            &[],
            &lt_pos("1.0", Some(20_000)),
        )
        .unwrap(),
        None
    );
    assert_eq!(
        verify_lighter_order_terminal_with_watermark(
            123,
            true,
            d("1.0"),
            d("1.0"),
            &[lt_active(123)],
            &[lt_hist(123, "canceled-ioc", "0", 0)],
            &lt_pos("1.0", Some(20_000)),
        )
        .unwrap(),
        None
    );
    assert_eq!(
        verify_lighter_order_terminal_with_watermark(
            123,
            true,
            d("1.0"),
            d("1.0"),
            &[],
            &[lt_hist(123, "open", "0.5", 20_000)],
            &lt_pos("1.5", Some(20_000)),
        )
        .unwrap(),
        None
    );
    assert_eq!(
        verify_lighter_order_terminal_with_watermark(
            123,
            true,
            d("1.0"),
            d("1.0"),
            &[],
            &[lt_hist(123, "filled", "0.5", 20_000)],
            &lt_pos("1.5", Some(19_999)),
        )
        .unwrap(),
        None
    );
    assert_eq!(
        verify_lighter_order_terminal_with_watermark(
            123,
            true,
            d("1.0"),
            d("1.0"),
            &[],
            &[lt_hist(123, "filled", "0.5", 20_000)],
            &lt_pos("1.5", None),
        )
        .unwrap(),
        None
    );
    assert_eq!(
        verify_lighter_order_terminal_with_watermark(
            123,
            true,
            d("1.0"),
            d("1.0"),
            &[],
            &[lt_hist(123, "filled", "0.5", 20_000)],
            &lt_pos("1.0", Some(20_000)),
        )
        .unwrap(),
        None
    );
    assert_eq!(
        verify_lighter_order_terminal_with_watermark(
            123,
            true,
            d("1.0"),
            d("1.0"),
            &[],
            &[lt_hist(123, "canceled-ioc", "0", 0)],
            &lt_pos("1.0", Some(20_000)),
        )
        .unwrap(),
        Some((d("0"), "canceled-ioc".to_owned()))
    );
    assert_eq!(
        verify_lighter_order_terminal_with_watermark(
            123,
            true,
            d("1.0"),
            d("1.0"),
            &[],
            &[lt_hist(123, "filled", "0.5", 20_000)],
            &lt_pos("1.5", Some(20_000)),
        )
        .unwrap(),
        Some((d("0.5"), "filled".to_owned()))
    );
    let foreign = HistoricalOrder {
        owner_account_index: 99,
        ..lt_hist(123, "filled", "0.5", 20_000)
    };
    assert!(
        verify_lighter_order_terminal_with_watermark(
            123,
            true,
            d("1.0"),
            d("1.0"),
            &[],
            &[foreign],
            &lt_pos("1.5", Some(20_000)),
        )
        .is_err()
    );
    assert!(
        verify_lighter_order_terminal_with_watermark(
            123,
            true,
            d("1.0"),
            d("1.0"),
            &[],
            &[lt_hist(123, "filled", "0.5", 0)],
            &lt_pos("1.5", Some(20_000)),
        )
        .is_err()
    );
}

#[test]
fn settle_dispatched_leg_outcome_retains_uncertain_and_releases_pre_submit() {
    let sys_clock = SystemClock;
    let clock = RelativeMonotonicClock::new(&sys_clock, sys_clock.now_monotonic_ns().0);
    let mut risk = PreTradeRiskPipeline::new(1_000.0).unwrap();
    let ledger = Arc::new(ExposureReservationLedger::new(SizeLots::new(1_000)));
    let jpath = std::env::temp_dir().join(format!("aleph-el-res-{}.jsonl", uuid::Uuid::new_v4()));
    let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();

    let mut active: HashMap<String, TrackedReservation> = HashMap::new();
    let pre_disp = mk_disp(
        "el-pre",
        SequentialLeg::Entropy,
        10,
        &mut risk,
        &mut journal,
        &ledger,
        &clock,
    );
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

    let unc_disp = mk_disp(
        "el-unc",
        SequentialLeg::Entropy,
        10,
        &mut risk,
        &mut journal,
        &ledger,
        &clock,
    );
    assert_eq!(ledger.reserved_lots(), SizeLots::new(10));
    assert!(
        settle_dispatched_leg_outcome::<()>(
            unc_disp,
            Err(LegDispatchError::Uncertain {
                err: anyhow::anyhow!("timeout"),
                meta: Box::new(mk_meta(
                    "el-unc",
                    SequentialLeg::Entropy,
                    "1.0",
                    "0",
                    None,
                    None
                )),
            }),
            &mut active
        )
        .is_err()
    );
    assert_eq!(ledger.reserved_lots(), SizeLots::new(10));
    assert!(active.contains_key("el-unc"));

    let mut empty_lookups = HashMap::new();
    empty_lookups.insert("el-unc".to_owned(), OrderLookup::Unknown);
    let settled = settle_shutdown_reservations_from_evidence_with_px(
        &mut active,
        "xyz:NVDA",
        Some(&[]),
        Some(&acct_state(20_000, "xyz:NVDA", "0.0")),
        &empty_lookups,
        Some(&[]),
        Some(&lt_pos("0.0", Some(20_000))),
        Some(&[]),
        |_, _, _, _| Ok(()),
    );
    assert!(settled.is_empty());
    assert!(active.contains_key("el-unc"));
    assert_eq!(ledger.reserved_lots(), SizeLots::new(10));
    let _ = active
        .remove("el-unc")
        .unwrap()
        .dispatched
        .release_terminal("test_cleanup");
    let _ = std::fs::remove_file(&jpath);
}

#[test]
fn shutdown_settlement_releases_only_individually_proven_reservations() {
    let sys_clock = SystemClock;
    let clock = RelativeMonotonicClock::new(&sys_clock, sys_clock.now_monotonic_ns().0);
    let mut risk = PreTradeRiskPipeline::new(1_000.0).unwrap();
    let ledger = Arc::new(ExposureReservationLedger::new(SizeLots::new(1_000)));
    let jpath = std::env::temp_dir().join(format!("aleph-el-sh-{}.jsonl", uuid::Uuid::new_v4()));
    let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();

    let mut active: HashMap<String, TrackedReservation> = HashMap::new();
    for (cid, leg, lots, coi) in [
        ("el-hl", SequentialLeg::Entropy, 10, None),
        ("el-lt-verified", SequentialLeg::Lighter, 15, Some(101)),
        ("el-lt-missing", SequentialLeg::Lighter, 20, Some(102)),
        ("el-lt-nocoi", SequentialLeg::Lighter, 25, None),
    ] {
        let disp = mk_disp(cid, leg, lots, &mut risk, &mut journal, &ledger, &clock);
        let _ = settle_dispatched_leg_outcome::<()>(
            disp,
            Err(LegDispatchError::Uncertain {
                err: anyhow::anyhow!("uncertain"),
                meta: Box::new(mk_meta(cid, leg, "2.0", "0.0", None, coi)),
            }),
            &mut active,
        );
    }
    assert_eq!(ledger.reserved_lots(), SizeLots::new(70));

    let mut hl_lookups = HashMap::new();
    hl_lookups.insert(
        "el-hl".to_owned(),
        OrderLookup::Found(LocatedOrder {
            order: OpenOrder {
                coin: "xyz:NVDA".into(),
                side: "B".into(),
                limit_px: "100.0".into(),
                sz: "1.5".into(),
                oid: 99,
                timestamp: 10_000,
                cloid: Some("el-hl".into()),
                original_size: Some("2.0".into()),
            },
            status: "canceled".into(),
            status_timestamp: 10_005,
        }),
    );

    // If callback fails, reservation MUST stay armed.
    let fail_settled = settle_shutdown_reservations_from_evidence_with_px(
        &mut active,
        "xyz:NVDA",
        Some(&[]),
        Some(&acct_state(20_000, "xyz:NVDA", "0.5")),
        &hl_lookups,
        Some(&[]),
        Some(&lt_pos("0.5", Some(20_000))),
        Some(&[lt_hist(101, "filled", "0.5", 19_000)]),
        |_, _, _, _| anyhow::bail!("journal write failed"),
    );
    assert!(fail_settled.is_empty());
    assert_eq!(active.len(), 4);
    assert_eq!(ledger.reserved_lots(), SizeLots::new(70));

    // Only el-hl and el-lt-verified have terminal + watermark proof; el-lt-missing and el-lt-nocoi stay armed.
    let ok_settled = settle_shutdown_reservations_from_evidence_with_px(
        &mut active,
        "xyz:NVDA",
        Some(&[]),
        Some(&acct_state(20_000, "xyz:NVDA", "0.5")),
        &hl_lookups,
        Some(&[]),
        Some(&lt_pos("0.5", Some(20_000))),
        Some(&[lt_hist(101, "filled", "0.5", 19_000)]),
        |_, _, _, _| Ok(()),
    );
    assert_eq!(ok_settled.len(), 2);
    assert!(!active.contains_key("el-hl"));
    assert!(!active.contains_key("el-lt-verified"));
    assert!(active.contains_key("el-lt-missing"));
    assert!(active.contains_key("el-lt-nocoi"));
    assert_eq!(ledger.reserved_lots(), SizeLots::new(45));

    for (_, entry) in active.drain() {
        let _ = entry.dispatched.release_terminal("test_cleanup");
    }
    let _ = std::fs::remove_file(&jpath);
}
