use super::*;

fn sample_terms(
    lot: Decimal,
    bpc: Decimal,
    min_contracts: Decimal,
    min_notional: Decimal,
) -> MarketTerms {
    MarketTerms {
        venue: "arcus".into(),
        market: "NVDA-PERP".into(),
        underlying_id: "NVDA".into(),
        payoff_id: "linear_perp".into(),
        quote: "USD".into(),
        settlement: "USDC".into(),
        base_per_contract: bpc,
        tick: Decimal::new(1, 2),
        lot,
        min_contracts,
        min_notional,
        taker_fee_bps: Decimal::ZERO,
        funding: FundingSchedule {
            interval_ms: 3_600_000,
            offset_ms: 0,
        },
    }
}

#[test]
fn ceil_base_to_lot_handles_zero_negative_step_and_overflow_without_panicking() {
    let zero_lot = sample_terms(Decimal::ZERO, Decimal::ONE, Decimal::ONE, Decimal::TEN);
    assert_eq!(
        zero_lot.ceil_base_to_lot(Decimal::new(125, 2)),
        Decimal::new(125, 2)
    );
    assert_eq!(
        zero_lot.ceil_base_to_lot(Decimal::new(-5, 0)),
        Decimal::ZERO
    );

    let zero_bpc = sample_terms(Decimal::ONE, Decimal::ZERO, Decimal::ONE, Decimal::TEN);
    assert_eq!(
        zero_bpc.ceil_base_to_lot(Decimal::new(3, 0)),
        Decimal::new(3, 0)
    );

    let neg_step = sample_terms(
        Decimal::new(-1, 0),
        Decimal::ONE,
        Decimal::ONE,
        Decimal::TEN,
    );
    assert_eq!(
        neg_step.ceil_base_to_lot(Decimal::new(7, 1)),
        Decimal::new(7, 1)
    );

    let normal = sample_terms(Decimal::new(5, 1), Decimal::ONE, Decimal::ONE, Decimal::TEN);
    assert_eq!(normal.ceil_base_to_lot(Decimal::new(-1, 0)), Decimal::ZERO);
    assert_eq!(
        normal.ceil_base_to_lot(Decimal::new(10, 1)),
        Decimal::new(10, 1)
    );
    assert_eq!(
        normal.ceil_base_to_lot(Decimal::new(11, 1)),
        Decimal::new(15, 1)
    );

    // Decimal::MAX is odd, so rounding up to step=2 overflows addition and must saturate.
    let step_two = sample_terms(Decimal::from(2), Decimal::ONE, Decimal::ONE, Decimal::ZERO);
    assert_eq!(step_two.ceil_base_to_lot(Decimal::MAX), Decimal::MAX);

    let tiny_step = sample_terms(
        Decimal::new(1, 28),
        Decimal::ONE,
        Decimal::ZERO,
        Decimal::ZERO,
    );
    assert_eq!(
        tiny_step.ceil_base_to_lot(Decimal::from(1_000)),
        Decimal::from(1_000)
    );
}

#[test]
fn min_base_and_without_notional_guard_zero_limit_zero_step_and_overflow() {
    let terms = sample_terms(
        Decimal::new(5, 1),
        Decimal::ONE,
        Decimal::ONE,
        Decimal::from(25),
    );
    // Zero and negative limit must not divide by zero.
    assert_eq!(terms.min_base(Decimal::ZERO), Decimal::ONE);
    assert_eq!(terms.min_base(Decimal::new(-10, 0)), Decimal::ONE);
    // Normal positive limit: 25 / 100 = 0.25 -> max(1, 0.25) = 1.0 -> ceil to 0.5 = 1.0.
    assert_eq!(terms.min_base(Decimal::from(100)), Decimal::ONE);
    // 25 / 20 = 1.25 -> ceil to 0.5 = 1.5.
    assert_eq!(terms.min_base(Decimal::from(20)), Decimal::new(15, 1));
    // Huge min_notional / tiny limit overflows division -> saturates to Decimal::MAX.
    assert_eq!(terms.min_base(Decimal::new(1, 28)), Decimal::MAX);

    // Zero step in min_base_without_notional must not panic.
    let zero_step = sample_terms(Decimal::ZERO, Decimal::ONE, Decimal::from(2), Decimal::TEN);
    assert_eq!(zero_step.min_base_without_notional(), Decimal::from(2));
    assert_eq!(zero_step.min_base(Decimal::ZERO), Decimal::from(2));

    // Multiplication overflow in min_contracts * base_per_contract and lot * base_per_contract.
    let mul_overflow = sample_terms(Decimal::MAX, Decimal::from(2), Decimal::MAX, Decimal::ZERO);
    assert_eq!(mul_overflow.min_base_without_notional(), Decimal::MAX);
    assert_eq!(mul_overflow.min_base(Decimal::ONE), Decimal::MAX);
}
