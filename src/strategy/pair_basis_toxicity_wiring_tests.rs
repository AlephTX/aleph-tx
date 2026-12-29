use super::*;
use crate::runtime::venue_port::VenueKind;
use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
use crate::strategy::kalman_basis::SessionRegime;

fn mk_spec(venue: VenueKind, market: &str) -> VenueMarketSpec {
    let mut s = test_support::test_spec(venue, market);
    s.tier = "growth_mode".to_owned();
    s.settlement_currency = Some("USDC".to_owned());
    s.min_order_notional_usd = 10.0;
    s
}

fn mk_book(ts: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    test_support::test_book_sz(ts, bid, "50", ask, "50")
}

fn mk_cfg(pair_id: &str) -> PairBasisConfig {
    let mut cfg = test_support::test_cfg(
        pair_id,
        mk_spec(VenueKind::TradeXyz, "xyz:NVDA"),
        mk_spec(VenueKind::Entropy, "io:NVDA"),
    );
    cfg.max_order_usd = 50.0;
    cfg
}

#[tokio::test]
async fn toxicity_guard_and_spread_surcharge_block_toxic_entries_while_exempting_exits() {
    let mut cfg = mk_cfg("nvda_tox");
    cfg.spread_cost_entry_coeff = 0.5;
    cfg.toxicity_guard = BasisToxicityGuardConfig {
        enabled: true,
        max_entry_primary_age_ms: 1_000,
        max_entry_hedge_age_ms: 1_000,
        max_entry_combined_spread_bps: 20.0,
        jump_window_ms: 3_000,
        max_hedge_abs_move_bps: 15.0,
    };
    let p = SimVenuePort::new(cfg.primary.clone(), 200.0).unwrap();
    let h = SimVenuePort::new(cfg.hedge.clone(), 200.0).unwrap();
    let mut coord =
        PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 400.0, 20_000, None).unwrap();
    let t0 = 1_700_000_000_000_u64;

    // 1. Combined spread = 24 bp (> 20 bp cap) -> MUST BLOCK entry even with +15 bp edge.
    p.set_book(mk_book(t0, "99.88", "100.00"));
    h.set_book(mk_book(t0, "100.15", "100.27"));
    let wide = coord.step(t0, None, SessionRegime::UsRth).await.unwrap();
    assert!(matches!(wide, PairStepOutcome::Hold { .. }), "{wide:?}");

    // 2. Combined spread = 10 bp -> spread_cost_entry_coeff (0.5) adds +5 bp on top of
    //    entry_bp (10) + 4-leg RT taker fees (3.6) => req_edge_bp = 18.6 bp.
    //    +16 bp edge MUST HOLD; +20 bp edge executes cleanly.
    let t1 = t0 + 4_000;
    p.set_book(mk_book(t1, "99.95", "100.00"));
    h.set_book(mk_book(t1, "100.16", "100.21"));
    let below = coord.step(t1, None, SessionRegime::UsRth).await.unwrap();
    assert!(matches!(below, PairStepOutcome::Hold { .. }), "{below:?}");

    let t2 = t1 + 4_000;
    p.set_book(mk_book(t2, "99.95", "100.00"));
    h.set_book(mk_book(t2, "100.20", "100.25"));
    p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    let entered = coord.step(t2, None, SessionRegime::UsRth).await.unwrap();
    assert!(
        matches!(
            entered,
            PairStepOutcome::PairedExecuted { kind: "enter", .. }
        ),
        "{entered:?}"
    );

    // 3. Sudden +30 bp hedge jump & wide spread right after entry: exit MUST remain 100% exempt!
    let t3 = t2 + 500;
    p.set_book(mk_book(t3, "100.55", "100.75"));
    h.set_book(mk_book(t3, "100.30", "100.50"));
    p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    let exited = coord.step(t3, None, SessionRegime::UsRth).await.unwrap();
    assert!(
        matches!(exited, PairStepOutcome::PairedExecuted { kind: "exit", .. }),
        "{exited:?}"
    );
}

#[test]
fn pair_basis_validate_delegates_core_spread_and_toxicity_and_keeps_pair_checks() {
    for ok_coeff in [0.0, 2.5, 5.0] {
        let mut c = mk_cfg("val_ok");
        c.spread_cost_entry_coeff = ok_coeff;
        assert!(c.validate().is_ok(), "coeff={ok_coeff}");
    }
    for bad_coeff in [f64::NAN, f64::INFINITY, -0.01, 5.01] {
        let mut c = mk_cfg("val_bad_coeff");
        c.spread_cost_entry_coeff = bad_coeff;
        c.daily_loss_limit_pct = 2.0; // core error must precede pair-specific check
        let err = c.validate().unwrap_err().to_string();
        assert!(
            err.contains("spread_cost_entry_coeff"),
            "{bad_coeff}: {err}"
        );
    }
    let mut bad_tox = mk_cfg("val_bad_tox");
    bad_tox.toxicity_guard = BasisToxicityGuardConfig {
        enabled: true,
        max_entry_combined_spread_bps: -1.0,
        ..Default::default()
    };
    bad_tox.daily_loss_limit_pct = 2.0;
    let err = bad_tox.validate().unwrap_err().to_string();
    assert!(err.contains("toxicity"), "{err}");

    let mut bad_pair = mk_cfg("val_bad_pair");
    bad_pair.orphan_unwind_slippage_bps = 5.0; // < slippage_bps (8.0)
    assert!(
        bad_pair
            .validate()
            .unwrap_err()
            .to_string()
            .contains("orphan_unwind_slippage_bps")
    );
}
