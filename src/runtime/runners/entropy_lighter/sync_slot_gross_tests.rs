use super::live_exec::{compute_slot_gross_components, portfolio_slot_id, sync_portfolio_ledger};
use crate::order_budget::SharedPortfolioGrossLedger;
use crate::strategy::sequential_basis::{
    EntropyLighterConfig, SequentialBasisEngine, SequentialLegConstraints,
};
use rust_decimal::Decimal;
use std::fs;

#[test]
fn sync_slot_gross_preserves_single_fill_notional_across_in_flight_and_post_fill() {
    let dir = std::env::temp_dir().join(format!("aleph-tx-slot-{}", uuid::Uuid::new_v4()));
    let ledger = SharedPortfolioGrossLedger::open(dir.join("shared_portfolio_gross.json")).unwrap();
    let cfg = EntropyLighterConfig::default();
    let mut engine =
        SequentialBasisEngine::new(cfg.clone(), SequentialLegConstraints::default(), 120_001, 1)
            .unwrap();

    // Paired inventory of +1.0 Entropy and -1.0 Lighter at $100 -> filled_gross = $200, in_flight = $0.
    engine.reconcile_positions(Decimal::ONE, -Decimal::ONE, 1_000, 1_000, 1_000);
    let (filled, in_flight) = compute_slot_gross_components(&engine, 100.0).unwrap();
    assert!((filled - 200.0).abs() < 1e-9);
    assert!(in_flight.abs() < 1e-9);

    let slot_id = portfolio_slot_id(&cfg);
    let total = ledger
        .sync_slot_gross(&slot_id, filled, 50.0, 1_100)
        .unwrap();
    let snap = ledger.read_slot_gross(&slot_id).unwrap().unwrap();
    // Regression guard: must be filled ($200) + in_flight ($50) = $250, never 2*filled ($450).
    assert!((total - 250.0).abs() < 1e-9);
    assert!((snap.filled_gross_usd - 200.0).abs() < 1e-9);
    assert!((snap.reserved_gross_usd - 250.0).abs() < 1e-9);

    let portfolio = (ledger.clone(), slot_id.clone(), 500.0);
    sync_portfolio_ledger(Some(&portfolio), &engine, 100.0, 1_200);
    let settled = ledger.read_slot_gross(&slot_id).unwrap().unwrap();
    assert!((settled.filled_gross_usd - 200.0).abs() < 1e-9);
    assert!((settled.reserved_gross_usd - 200.0).abs() < 1e-9);

    let _ = fs::remove_dir_all(&dir);
}
