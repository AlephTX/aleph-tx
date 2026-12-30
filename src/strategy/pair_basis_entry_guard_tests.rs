use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
use crate::runtime::venue_port::{LegRole, VenueKind, VenueMarketSpec};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::pair_basis::{
    FxQuote, PairBasisConfig, PairBasisCoordinator, PairStepOutcome, test_support,
};
use crate::strategy::venue_guards::ReferenceOracleSample;
use aleph_domain::{Clock, MonotonicNs};
use rust_decimal::Decimal;
use std::str::FromStr;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn mk_spec(venue: VenueKind, market: &str, ccy: &str) -> VenueMarketSpec {
    let mut s = test_support::test_spec(venue, market);
    s.tier = "growth_mode".to_owned();
    s.settlement_currency = Some(ccy.to_owned());
    s.min_order_notional_usd = 10.0;
    s
}

fn mk_book(ts: u64, bid: &str, ask: &str, sz: &str) -> NormalizedLegBook {
    test_support::test_book_sz(ts, bid, sz, ask, sz)
}

fn mk_l2_book(ts: u64, bids: &[(&str, &str)], asks: &[(&str, &str)]) -> NormalizedLegBook {
    let bid_v: Vec<(Decimal, Decimal)> = bids.iter().map(|(p, s)| (dec(p), dec(s))).collect();
    let ask_v: Vec<(Decimal, Decimal)> = asks.iter().map(|(p, s)| (dec(p), dec(s))).collect();
    NormalizedLegBook {
        bid_px: bid_v[0].0,
        bid_sz: bid_v[0].1,
        ask_px: ask_v[0].0,
        ask_sz: ask_v[0].1,
        source_ms: ts,
        receipt_ms: ts,
        bids: bid_v,
        asks: ask_v,
    }
}

#[derive(Clone)]
struct StepClock(Arc<AtomicU64>);

impl Clock for StepClock {
    fn now_unix_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
    fn now_unix_ns(&self) -> u64 {
        self.0.load(Ordering::SeqCst).saturating_mul(1_000_000)
    }
    fn now_monotonic_ns(&self) -> MonotonicNs {
        MonotonicNs(self.0.load(Ordering::SeqCst).saturating_mul(1_000_000))
    }
}

fn make_fast_pair(
    cfg_tweak: impl FnOnce(&mut PairBasisConfig),
) -> (
    PairBasisCoordinator<SimVenuePort, SimVenuePort>,
    SimVenuePort,
    SimVenuePort,
) {
    let mut cfg = test_support::test_cfg(
        "hl_xyz_shm_guard",
        mk_spec(VenueKind::TradeXyz, "xyz:NVDA", "USDC"),
        mk_spec(VenueKind::Entropy, "io:NVDA", "USDC"),
    );
    cfg.max_order_usd = 50.0;
    cfg.max_book_age_ms = 5_000;
    cfg_tweak(&mut cfg);
    cfg.validate().unwrap();
    let p = SimVenuePort::new(cfg.primary.clone(), 300.0).unwrap();
    let h = SimVenuePort::new(cfg.hedge.clone(), 300.0).unwrap();
    p.set_fast_book_max_age_ms(Some(5_000));
    h.set_fast_book_max_age_ms(Some(5_000));
    let coord = PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 600.0, 20_000, None).unwrap();
    (coord, p, h)
}

#[tokio::test]
async fn pre_dispatch_fast_book_blocks_evaporated_edge_unmarketable_leg1_and_thin_leg2() {
    // Wednesday 2026-12-16 16:00:00 UTC (mid-US RTH).
    let t0 = 1_797_436_800_000_u64;

    // 1a. Hedge fast book moves down from 100.20 (+20bp) to 100.10 (+10bp < 15bp req_edge_bp) while
    //     remaining marketable inside second_wire_px (100.05 at 15bp slippage) ->
    //     blocked specifically with pre_dispatch_entry_edge_evaporated and 0 orders submitted.
    {
        let (mut coord, p, h) = make_fast_pair(|c| {
            c.first_leg_override = Some(LegRole::Primary);
            c.entry_bp = 15.0;
            c.slippage_bps = 15.0;
        });
        p.set_book(mk_book(t0, "99.98", "100.00", "50"));
        h.set_book(mk_book(t0, "100.20", "100.22", "50"));
        let clk_val = Arc::new(AtomicU64::new(t0));
        let clk = StepClock(Arc::clone(&clk_val));
        let h_mut = h.clone();
        let bumped = Arc::clone(&clk_val);
        let out = coord
            .step_live(
                &clk,
                |_, _, _| None,
                move |_| {
                    bumped.store(t0 + 20, Ordering::SeqCst);
                    h_mut.set_book(mk_book(t0 + 20, "100.10", "100.12", "50"));
                    None
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(out, PairStepOutcome::Hold { ref reason } if reason == "pre_dispatch_entry_edge_evaporated"),
            "expected edge evaporation block, got {out:?}"
        );
        assert!(p.submitted_orders().is_empty());
        assert!(h.submitted_orders().is_empty());
    }

    // 1b. Hedge fast book drops below Leg-2 protective sell limit (100.02 < 100.05) ->
    //     blocked with pre_dispatch_leg2_unmarketable.
    {
        let (mut coord, p, h) = make_fast_pair(|c| {
            c.first_leg_override = Some(LegRole::Primary);
            c.entry_bp = 15.0;
            c.slippage_bps = 15.0;
        });
        p.set_book(mk_book(t0, "99.98", "100.00", "50"));
        h.set_book(mk_book(t0, "100.20", "100.22", "50"));
        let clk_val = Arc::new(AtomicU64::new(t0));
        let clk = StepClock(Arc::clone(&clk_val));
        let h_mut = h.clone();
        let bumped = Arc::clone(&clk_val);
        let out = coord
            .step_live(
                &clk,
                |_, _, _| None,
                move |_| {
                    bumped.store(t0 + 20, Ordering::SeqCst);
                    h_mut.set_book(mk_book(t0 + 20, "100.02", "100.04", "50"));
                    None
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(out, PairStepOutcome::Hold { ref reason } if reason == "pre_dispatch_leg2_unmarketable"),
            "expected leg2 unmarketable block, got {out:?}"
        );
        assert!(p.submitted_orders().is_empty());
    }

    // 2. Primary fast book ask jumps above Leg-1 IOC limit before wire send ->
    //    blocked with pre_dispatch_leg1_unmarketable.
    {
        let (mut coord, p, h) = make_fast_pair(|c| {
            c.first_leg_override = Some(LegRole::Primary);
        });
        p.set_book(mk_book(t0, "99.98", "100.00", "50"));
        h.set_book(mk_book(t0, "100.20", "100.22", "50"));
        let clk_val = Arc::new(AtomicU64::new(t0));
        let clk = StepClock(Arc::clone(&clk_val));
        let p_mut = p.clone();
        let bumped = Arc::clone(&clk_val);
        let out = coord
            .step_live(
                &clk,
                |_, _, _| None,
                move |_| {
                    bumped.store(t0 + 20, Ordering::SeqCst);
                    p_mut.set_book(mk_book(t0 + 20, "100.50", "100.55", "50"));
                    None
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(out, PairStepOutcome::Hold { ref reason } if reason == "pre_dispatch_leg1_unmarketable"),
            "expected leg1 unmarketable block, got {out:?}"
        );
        assert!(p.submitted_orders().is_empty());
    }

    // 3. Leg-2 depth evaporates below required coverage (leg2_liquidity_guard enabled, 2x ratio) ->
    //    blocked with thin_leg2_entry_book and increments leg2_liquidity_blocks.
    {
        let (mut coord, p, h) = make_fast_pair(|c| {
            c.first_leg_override = Some(LegRole::Primary);
            c.leg2_liquidity_guard.enabled = true;
            c.leg2_liquidity_guard.min_coverage_ratio = 2.0;
            c.leg2_liquidity_guard.require_l2_depth = true;
        });
        p.set_book(mk_book(t0, "99.98", "100.00", "50"));
        h.set_book(mk_l2_book(
            t0,
            &[("100.20", "5"), ("100.19", "5")],
            &[("100.22", "5"), ("100.23", "5")],
        ));
        let clk_val = Arc::new(AtomicU64::new(t0));
        let clk = StepClock(Arc::clone(&clk_val));
        let h_mut = h.clone();
        let bumped = Arc::clone(&clk_val);
        let out = coord
            .step_live(
                &clk,
                |_, _, _| None,
                move |_| {
                    bumped.store(t0 + 20, Ordering::SeqCst);
                    h_mut.set_book(mk_l2_book(
                        t0 + 20,
                        &[("100.20", "0.15"), ("100.19", "0.15")],
                        &[("100.22", "5"), ("100.23", "5")],
                    ));
                    None
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(out, PairStepOutcome::Hold { ref reason } if reason == "thin_leg2_entry_book"),
            "expected thin_leg2_entry_book, got {out:?}"
        );
        assert_eq!(coord.metrics().leg2_liquidity_blocks, 1);
        assert!(p.submitted_orders().is_empty());
    }

    // 4. Leg-2 degrades to L1-only with require_l2_depth=true -> leg2_l1_only_blocked.
    {
        let (mut coord, p, h) = make_fast_pair(|c| {
            c.first_leg_override = Some(LegRole::Hedge);
            c.leg2_liquidity_guard.enabled = true;
            c.leg2_liquidity_guard.require_l2_depth = true;
        });
        p.set_book(mk_l2_book(
            t0,
            &[("99.98", "10"), ("99.97", "10")],
            &[("100.00", "10"), ("100.01", "10")],
        ));
        h.set_book(mk_book(t0, "100.20", "100.22", "50"));
        let clk_val = Arc::new(AtomicU64::new(t0));
        let clk = StepClock(Arc::clone(&clk_val));
        let p_mut = p.clone();
        let bumped = Arc::clone(&clk_val);
        let out = coord
            .step_live(
                &clk,
                |_, _, _| None,
                move |_| {
                    bumped.store(t0 + 20, Ordering::SeqCst);
                    p_mut.set_book(mk_book(t0 + 20, "99.98", "100.00", "50"));
                    None
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(out, PairStepOutcome::Hold { ref reason } if reason == "leg2_l1_only_blocked"),
            "expected leg2_l1_only_blocked for Hedge-first pair, got {out:?}"
        );
        assert!(h.submitted_orders().is_empty());
    }

    // 5. With leg2_liquidity_guard disabled, Leg-2 depth falling below qty blocks via
    //    pre_dispatch_leg2_thin_book.
    {
        let (mut coord, p, h) = make_fast_pair(|c| {
            c.first_leg_override = Some(LegRole::Primary);
        });
        p.set_book(mk_book(t0, "99.98", "100.00", "50"));
        h.set_book(mk_book(t0, "100.20", "100.22", "50"));
        let clk_val = Arc::new(AtomicU64::new(t0));
        let clk = StepClock(Arc::clone(&clk_val));
        let h_mut = h.clone();
        let bumped = Arc::clone(&clk_val);
        let out = coord
            .step_live(
                &clk,
                |_, _, _| None,
                move |_| {
                    bumped.store(t0 + 20, Ordering::SeqCst);
                    h_mut.set_book(mk_book(t0 + 20, "100.20", "100.22", "0.05"));
                    None
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(out, PairStepOutcome::Hold { ref reason } if reason == "pre_dispatch_leg2_thin_book"),
            "expected pre_dispatch_leg2_thin_book, got {out:?}"
        );
        assert!(p.submitted_orders().is_empty());
    }
}

#[tokio::test]
async fn pre_dispatch_fast_book_fx_oracle_older_snapshot_immunity_and_exit_exemption() {
    let t0 = 1_797_436_800_000_u64;

    // 1. Cross-stablecoin Arcus(USDG) / TradeXyz(USDC):
    //    (a) Identical raw USDG snapshot must NOT falsely trigger FX mismatch;
    //    (b) Older lagging SHM snapshot (receipt_ms < decision) must be ignored and allow entry;
    //    (c) Newer raw USDG book shifting mid +40bp away from oracle triggers oracle_divergence_reduce_only;
    //    (d) Exits remain 100% exempt even when fast SHM flips adversely.
    let mut cfg = test_support::test_cfg(
        "arcus_xyz_shm_fx",
        mk_spec(VenueKind::Arcus, "NVDA-USD", "USDG"),
        mk_spec(VenueKind::TradeXyz, "xyz:NVDA", "USDC"),
    );
    cfg.max_order_usd = 50.0;
    cfg.max_book_age_ms = 5_000;
    cfg.first_leg_override = Some(LegRole::Primary);
    cfg.cross_stablecoin_max_depeg_bps = 30.0;
    cfg.market_meta.max_oracle_divergence_bps = 25.0;
    cfg.validate().unwrap();

    let p = SimVenuePort::new(cfg.primary.clone(), 300.0).unwrap();
    let h = SimVenuePort::new(cfg.hedge.clone(), 300.0).unwrap();
    p.set_fast_book_max_age_ms(Some(5_000));
    h.set_fast_book_max_age_ms(Some(5_000));
    let mut coord =
        PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 600.0, 20_000, None).unwrap();

    // USDG = 0.9975 -> raw 100.25 USDG scales to ~100.00 USDC; hedge 100.20 USDC (+20bp edge).
    let fx = FxQuote::new(0.9975, 1.0, t0);
    p.set_book(mk_book(t0, "100.23", "100.25", "50"));
    h.set_book(mk_book(t0, "100.20", "100.22", "50"));
    h.set_oracle_sample(Some(ReferenceOracleSample {
        source_id: "hl_xyz".into(),
        price: dec("100.10"),
        source_ms: t0 - 50,
        receipt_ms: t0 - 50,
    }));

    // (c) Newer fast books jump both legs +40bp (still +20bp edge & marketable, but now +40bp from
    //     100.10 oracle > 25bp max_oracle_divergence_bps) -> blocked via oracle_divergence_reduce_only!
    {
        let clk_val = Arc::new(AtomicU64::new(t0));
        let clk = StepClock(Arc::clone(&clk_val));
        let (p_mut, h_mut, bumped) = (p.clone(), h.clone(), Arc::clone(&clk_val));
        let out = coord
            .step_live(
                &clk,
                |_, _, _| Some(fx),
                move |_| {
                    bumped.store(t0 + 20, Ordering::SeqCst);
                    // Keep Leg-1 ask <= first_wire_px while moving Hedge +45bp above oracle!
                    h_mut.set_book(mk_book(t0 + 20, "100.55", "100.57", "50"));
                    p_mut.set_book(mk_book(t0 + 20, "100.23", "100.25", "50"));
                    None
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(out, PairStepOutcome::Hold { ref reason } if reason == "oracle_divergence_reduce_only"),
            "newer fast book diverging from live oracle must block entry: {out:?}"
        );
        assert!(p.submitted_orders().is_empty());
    }

    // (b) Reset to clean decision books; install an OLDER lagging SHM snapshot during pre-dispatch
    //     (receipt_ms = t0 - 500 < t0) -> ignored so entry succeeds cleanly!
    let t1 = t0 + 100;
    let fx1 = FxQuote::new(0.9975, 1.0, t1);
    p.set_book(mk_book(t1, "100.23", "100.25", "50"));
    h.set_book(mk_book(t1, "100.20", "100.22", "50"));
    p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    {
        let clk_val = Arc::new(AtomicU64::new(t1));
        let clk = StepClock(Arc::clone(&clk_val));
        let h_mut = h.clone();
        let entered = coord
            .step_live(
                &clk,
                |_, _, _| Some(fx1),
                move |_| {
                    // Lagging SHM snapshot with terrible edge MUST be ignored because receipt_ms < t1.
                    h_mut.set_book(mk_book(t1 - 500, "99.00", "99.02", "0.01"));
                    None
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(
                entered,
                PairStepOutcome::PairedExecuted { kind: "enter", .. }
            ),
            "older fast book must never block valid entry: {entered:?}"
        );
    }

    // (d) Open-position exit MUST remain 100% exempt even if fast book collapses pre-dispatch!
    let t2 = t1 + 500;
    let fx2 = FxQuote::new(0.9975, 1.0, t2);
    p.set_book(mk_book(t2, "100.55", "100.57", "50"));
    h.set_book(mk_book(t2, "100.18", "100.20", "50"));
    p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    {
        let clk_val = Arc::new(AtomicU64::new(t2));
        let clk = StepClock(Arc::clone(&clk_val));
        let h_mut = h.clone();
        let exited = coord
            .step_live(
                &clk,
                |_, _, _| Some(fx2),
                move |_| {
                    h_mut.set_book(mk_book(t2 + 10, "105.00", "105.02", "0.01"));
                    None
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(exited, PairStepOutcome::PairedExecuted { kind: "exit", .. }),
            "exit must remain exempt from pre-dispatch fast-book entry guard: {exited:?}"
        );
    }

    // 2. Sudden pre-dispatch bad-tick dislocation (> max_entry_bp), toxicity wide spread, and
    //    Leg-2 jump velocity must all fail closed before wire dispatch.
    {
        let (mut coord, p, h) = make_fast_pair(|c| {
            c.first_leg_override = Some(LegRole::Primary);
            c.max_entry_bp = 80.0;
        });
        p.set_book(mk_book(t0, "99.98", "100.00", "50"));
        h.set_book(mk_book(t0, "100.20", "100.22", "50"));
        let clk_val = Arc::new(AtomicU64::new(t0));
        let clk = StepClock(Arc::clone(&clk_val));
        let (h_mut, bumped) = (h.clone(), Arc::clone(&clk_val));
        let out = coord
            .step_live(
                &clk,
                |_, _, _| None,
                move |_| {
                    bumped.store(t0 + 20, Ordering::SeqCst);
                    // +120bp dislocation > 80bp max_entry_bp.
                    h_mut.set_book(mk_book(t0 + 20, "101.20", "101.22", "50"));
                    None
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(out, PairStepOutcome::Hold { ref reason } if reason == "leung_li_structural_cap"),
            "expected leung_li_structural_cap on pre-dispatch dislocation spike, got {out:?}"
        );
        assert!(p.submitted_orders().is_empty());
    }
    {
        let (mut coord, p, h) = make_fast_pair(|c| {
            c.first_leg_override = Some(LegRole::Primary);
            c.toxicity_guard.enabled = true;
            c.toxicity_guard.max_entry_combined_spread_bps = 10.0;
        });
        p.set_book(mk_book(t0, "99.98", "100.00", "50"));
        h.set_book(mk_book(t0, "100.20", "100.22", "50"));
        let clk_val = Arc::new(AtomicU64::new(t0));
        let clk = StepClock(Arc::clone(&clk_val));
        let (h_mut, bumped) = (h.clone(), Arc::clone(&clk_val));
        let out = coord
            .step_live(
                &clk,
                |_, _, _| None,
                move |_| {
                    bumped.store(t0 + 20, Ordering::SeqCst);
                    h_mut.set_book(mk_book(t0 + 20, "100.20", "100.35", "50"));
                    None
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(out, PairStepOutcome::Hold { ref reason } if reason == "toxicity_wide_spread"),
            "expected toxicity_wide_spread, got {out:?}"
        );
        assert!(p.submitted_orders().is_empty());
    }
    {
        let (mut coord, p, h) = make_fast_pair(|c| {
            c.first_leg_override = Some(LegRole::Primary);
            c.leg2_liquidity_guard.enabled = true;
            c.leg2_liquidity_guard.max_leg2_abs_move_bps = 10.0;
        });
        p.set_book(mk_book(t0, "99.98", "100.00", "50"));
        h.set_book(mk_book(t0, "100.20", "100.22", "50"));
        let clk_val = Arc::new(AtomicU64::new(t0));
        let clk = StepClock(Arc::clone(&clk_val));
        let (h_mut, bumped) = (h.clone(), Arc::clone(&clk_val));
        let out = coord
            .step_live(
                &clk,
                |_, _, _| None,
                move |_| {
                    bumped.store(t0 + 20, Ordering::SeqCst);
                    h_mut.set_book(mk_book(t0 + 20, "100.40", "100.42", "50"));
                    None
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(out, PairStepOutcome::Hold { ref reason } if reason == "leg2_jump_velocity"),
            "expected leg2_jump_velocity, got {out:?}"
        );
        assert!(p.submitted_orders().is_empty());
    }
}

async fn step_at(
    coord: &mut PairBasisCoordinator<SimVenuePort, SimVenuePort>,
    t_dec: u64,
    t_pre: u64,
    on_pre: impl FnOnce() + Send,
) -> PairStepOutcome {
    let clk_val = Arc::new(AtomicU64::new(t_dec));
    let clk = StepClock(Arc::clone(&clk_val));
    let mut on_pre = Some(on_pre);
    coord
        .step_live(
            &clk,
            |_, _, _| None,
            move |_| {
                clk_val.store(t_pre, Ordering::SeqCst);
                if let Some(f) = on_pre.take() {
                    f();
                }
                None
            },
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn pre_dispatch_fast_book_blocks_same_ms_conflict_stub_l1_and_cumulative_jump() {
    let t0 = 1_797_436_800_000_u64;

    // 1. Same-source conflicting fast book (same source_ms, bumped receipt_ms, mutated BBO)
    //    must fail closed with hedge_book_same_ms_conflict even if the mutated quote looks wider.
    {
        let (mut coord, p, h) = make_fast_pair(|c| c.first_leg_override = Some(LegRole::Primary));
        p.set_book(mk_book(t0, "99.98", "100.00", "50"));
        h.set_book(mk_book(t0, "100.20", "100.22", "50"));
        let h_mut = h.clone();
        let out = step_at(&mut coord, t0, t0 + 15, move || {
            let mut conflicted = mk_book(t0, "100.25", "100.27", "50");
            conflicted.receipt_ms = t0 + 15;
            h_mut.set_book(conflicted);
        })
        .await;
        assert!(
            matches!(out, PairStepOutcome::Hold { ref reason } if reason == "hedge_book_same_ms_conflict"),
            "expected hedge_book_same_ms_conflict, got {out:?}"
        );
        assert!(p.submitted_orders().is_empty());
    }

    // 2. Same-source identical heartbeat duplicate must remain unchanged and allow valid entry.
    {
        let (mut coord, p, h) = make_fast_pair(|c| c.first_leg_override = Some(LegRole::Primary));
        p.set_book(mk_book(t0, "99.98", "100.00", "50"));
        h.set_book(mk_book(t0, "100.20", "100.22", "50"));
        p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        let h_mut = h.clone();
        let out = step_at(&mut coord, t0, t0 + 15, move || {
            let mut dup = mk_book(t0, "100.20", "100.22", "50");
            dup.receipt_ms = t0 + 15;
            h_mut.set_book(dup);
        })
        .await;
        assert!(
            matches!(out, PairStepOutcome::PairedExecuted { kind: "enter", .. }),
            "same-source identical duplicate should remain unchanged and execute: {out:?}"
        );
    }

    // 3. Stub L1 + negative-EV L2: plan_arb catches multi-level depth collapse before wire send.
    {
        let (mut coord, p, h) = make_fast_pair(|c| {
            c.first_leg_override = Some(LegRole::Primary);
            c.entry_bp = 15.0;
            c.slippage_bps = 15.0;
        });
        p.set_book(mk_l2_book(
            t0,
            &[("99.98", "50"), ("99.97", "50")],
            &[("100.00", "50"), ("100.01", "50")],
        ));
        h.set_book(mk_l2_book(
            t0,
            &[("100.20", "50"), ("100.19", "50")],
            &[("100.22", "50"), ("100.23", "50")],
        ));
        let p_mut = p.clone();
        let out = step_at(&mut coord, t0, t0 + 20, move || {
            p_mut.set_book(mk_l2_book(
                t0 + 20,
                &[("99.98", "50"), ("99.97", "50")],
                &[("100.00", "0.02"), ("100.12", "50")],
            ));
        })
        .await;
        assert!(
            matches!(out, PairStepOutcome::Hold { ref reason } if reason == "pre_dispatch_thin_entry_book"),
            "stub L1 backed by negative-EV L2 must fail closed via plan_arb: {out:?}"
        );
        assert!(p.submitted_orders().is_empty());
    }

    // 4. Cumulative multi-tick + pre-dispatch jump inside jump_window_ms.
    {
        let (mut coord, p, h) = make_fast_pair(|c| {
            c.first_leg_override = Some(LegRole::Primary);
            c.entry_bp = 12.0;
            c.toxicity_guard.enabled = true;
            c.toxicity_guard.jump_window_ms = 3_000;
            c.toxicity_guard.max_hedge_abs_move_bps = 10.0;
        });
        p.set_book(mk_book(t0, "99.90", "99.92", "50"));
        h.set_book(mk_book(t0, "99.99", "100.01", "50"));
        assert!(matches!(
            step_at(&mut coord, t0, t0, || {}).await,
            PairStepOutcome::Hold { .. }
        ));
        let t1 = t0 + 100;
        p.set_book(mk_book(t1, "99.80", "99.82", "50"));
        h.set_book(mk_book(t1, "100.06", "100.08", "50"));
        let h_mut = h.clone();
        let out = step_at(&mut coord, t1, t1 + 20, move || {
            h_mut.set_book(mk_book(t1 + 20, "100.11", "100.13", "50"));
        })
        .await;
        assert!(
            matches!(out, PairStepOutcome::Hold { ref reason } if reason == "toxicity_hedge_jump_velocity"),
            "cumulative window + pre-dispatch jump must block via toxicity_hedge_jump_velocity: {out:?}"
        );
        assert!(p.submitted_orders().is_empty());
    }
}

#[tokio::test]
async fn pre_dispatch_fast_book_handles_window_extremum_eviction_and_untimestamped_reads() {
    let base = 1_797_436_800_000_u64;

    // 1. Carbon R3 P1-1 exact counterexample: oldest extremum at t+1_010 (100.00) ages out across
    //    now_ms = t+4_020 (W=3_000 -> cutoff t+1_020), while intermediate sample at t+2_000 (100.02)
    //    remains in-window (+10.99bp > 10bp) -> MUST block BOTH toxicity & Leg-2!
    for check_leg2 in [false, true] {
        let (mut coord, p, h) = make_fast_pair(|c| {
            c.first_leg_override = Some(LegRole::Primary);
            c.entry_bp = 12.0;
            if check_leg2 {
                c.leg2_liquidity_guard.enabled = true;
                c.leg2_liquidity_guard.jump_window_ms = 3_000;
                c.leg2_liquidity_guard.max_leg2_abs_move_bps = 10.0;
            } else {
                c.toxicity_guard.enabled = true;
                c.toxicity_guard.jump_window_ms = 3_000;
                c.toxicity_guard.max_hedge_abs_move_bps = 10.0;
            }
        });
        p.set_book(mk_book(base + 1_010, "99.92", "99.94", "50"));
        h.set_book(mk_book(base + 1_010, "99.99", "100.01", "50"));
        assert!(matches!(
            step_at(&mut coord, base + 1_010, base + 1_010, || {}).await,
            PairStepOutcome::Hold { .. }
        ));
        p.set_book(mk_book(base + 2_000, "99.94", "99.96", "50"));
        h.set_book(mk_book(base + 2_000, "100.01", "100.03", "50"));
        assert!(matches!(
            step_at(&mut coord, base + 2_000, base + 2_000, || {}).await,
            PairStepOutcome::Hold { .. }
        ));
        p.set_book(mk_book(base + 4_000, "99.80", "99.82", "50"));
        h.set_book(mk_book(base + 4_000, "100.07", "100.09", "50"));
        let h_mut = h.clone();
        let out = step_at(&mut coord, base + 4_000, base + 4_020, move || {
            h_mut.set_book(mk_book(base + 4_020, "100.12", "100.14", "50"));
        })
        .await;
        let expected = if check_leg2 {
            "leg2_jump_velocity"
        } else {
            "toxicity_hedge_jump_velocity"
        };
        assert!(
            matches!(out, PairStepOutcome::Hold { ref reason } if reason == expected),
            "evicted oldest extremum must fall back to surviving in-window sample ({expected}): {out:?}"
        );
        assert!(p.submitted_orders().is_empty());
    }

    // 2. Carbon R3 P1-2: Un-timestamped (source_ms == 0) fast-book read with bumped receipt_ms
    //    never false-rejects Leg-2 on identical content and never masks oracle divergence.
    {
        let (mut coord, p, h) = make_fast_pair(|c| {
            c.first_leg_override = Some(LegRole::Primary);
            c.leg2_liquidity_guard.enabled = true;
            c.leg2_liquidity_guard.max_leg2_book_age_ms = 1_000;
        });
        p.set_book(mk_book(base, "99.98", "100.00", "50"));
        h.set_book(mk_book(base, "100.20", "100.22", "50"));
        p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        let h_mut = h.clone();
        let out = step_at(&mut coord, base, base + 20, move || {
            let mut unts = mk_book(base, "100.20", "100.22", "50");
            unts.source_ms = 0;
            unts.receipt_ms = base + 20;
            h_mut.set_book(unts);
        })
        .await;
        assert!(
            matches!(out, PairStepOutcome::PairedExecuted { kind: "enter", .. }),
            "un-timestamped duplicate heartbeat must not false-reject Leg-2: {out:?}"
        );
    }
    {
        let (mut coord, p, h) = make_fast_pair(|c| {
            c.first_leg_override = Some(LegRole::Primary);
            c.market_meta.max_oracle_divergence_bps = 25.0;
        });
        p.set_book(mk_book(base, "99.98", "100.00", "50"));
        h.set_book(mk_book(base, "100.20", "100.22", "50"));
        h.set_oracle_sample(Some(ReferenceOracleSample {
            source_id: "hl_xyz".into(),
            price: dec("100.10"),
            source_ms: base - 20,
            receipt_ms: base - 20,
        }));
        let h_mut = h.clone();
        let out = step_at(&mut coord, base, base + 20, move || {
            h_mut.set_oracle_sample(Some(ReferenceOracleSample {
                source_id: "hl_xyz".into(),
                price: dec("100.60"),
                source_ms: base + 15,
                receipt_ms: base + 15,
            }));
            let mut unts = mk_book(base, "100.55", "100.57", "50");
            unts.source_ms = 0;
            unts.receipt_ms = base + 20;
            h_mut.set_book(unts);
        })
        .await;
        assert!(
            matches!(out, PairStepOutcome::Hold { ref reason } if reason == "oracle_divergence_reduce_only"),
            "un-timestamped read must not mask oracle divergence on source-timestamped book: {out:?}"
        );
        assert!(p.submitted_orders().is_empty());
    }
}
