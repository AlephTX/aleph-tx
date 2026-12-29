use super::*;

const SLOT: u64 = 1_793_991_600_000;
const A: &str = "0x010461c14e146ac35fe42271bdc1134ee31c703a";
const B: &str = "0x31ca8395cf837de08b24da3f660e77761dfb974b";

fn decimal(value: &str) -> Decimal {
    value.parse().unwrap()
}

fn evidence() -> (Policy, RawEvidence) {
    let policy = Policy {
        coin: "ETH".into(),
        schedule: FundingSchedule {
            interval_ms: 3_600_000,
            offset_ms: 0,
        },
        funding_guard_ms: 1_000,
        cash_tolerance_quote: decimal("0.000001"),
        min_witnesses: 2,
        public_witness_addresses: vec![A.into(), B.into()],
    };
    let time = SLOT + 28;
    let funding_rate = decimal("0.0000125");
    let event = |usdc, szi| LedgerEvent {
        time,
        hash: None,
        delta: LedgerDelta {
            kind: "funding".into(),
            coin: "ETH".into(),
            usdc: decimal(usdc),
            szi: decimal(szi),
            funding_rate,
            n_samples: None,
        },
    };
    let raw = RawEvidence {
        first_slot_ms: SLOT,
        last_slot_ms: SLOT,
        market_rates: vec![MarketRate {
            coin: "ETH".into(),
            time,
            funding_rate,
            premium: None,
        }],
        public_ledger: BTreeMap::from([
            (A.into(), vec![event("-0.041615", "1.492")]),
            (B.into(), vec![event("0.052036", "-1.8656")]),
        ]),
    };
    (policy, raw)
}

#[test]
fn opposite_positions_constrain_same_settlement_cashflow() {
    let (policy, raw) = evidence();
    let audit = reconcile(&policy, &raw).unwrap();
    assert_eq!(audit.slots[0].witnesses, 2);
    assert_eq!(audit.slots[0].rejection, None);
    let settlement = audit.witnessed_settlements[0];
    assert_eq!(settlement.at_ms, SLOT);
    assert_eq!(settlement.exchange_time_ms, SLOT + 28);
    assert!(settlement.valid(policy.schedule, policy.funding_guard_ms));
    // For each public position, the receipt intersects the common unit
    // cash interval within the allowed reporting tolerance.
    for row in raw.public_ledger.values().flatten() {
        let a = settlement.long_cash_low_per_base * row.delta.szi;
        let b = settlement.long_cash_high_per_base * row.delta.szi;
        let (low, high) = (a.min(b), a.max(b));
        assert!(row.delta.usdc + policy.cash_tolerance_quote >= low);
        assert!(row.delta.usdc - policy.cash_tolerance_quote <= high);
    }
    assert!(
        settlement.long_cash_high_per_base - settlement.long_cash_low_per_base
            < decimal("0.000001")
    );
}

#[test]
fn timestamp_and_rate_conflicts_do_not_pass_as_coverage() {
    let (policy, mut raw) = evidence();
    raw.public_ledger.get_mut(B).unwrap()[0].time += 1;
    let audit = reconcile(&policy, &raw).unwrap();
    assert_eq!(audit.slots[0].rejection, Some(Rejection::TooFewWitnesses));
    assert!(audit.witnessed_settlements.is_empty());

    let (policy, mut raw) = evidence();
    raw.public_ledger.get_mut(B).unwrap()[0].delta.funding_rate = decimal("0.00005");
    assert_eq!(
        reconcile(&policy, &raw).unwrap().slots[0].rejection,
        Some(Rejection::InconsistentLedgerPayment)
    );
}

#[test]
fn disjoint_cash_intervals_and_duplicate_rows_are_rejected() {
    let (policy, mut raw) = evidence();
    raw.public_ledger.get_mut(B).unwrap()[0].delta.usdc = decimal("0.09");
    assert_eq!(
        reconcile(&policy, &raw).unwrap().slots[0].rejection,
        Some(Rejection::InconsistentCashBounds)
    );
    let (policy, mut raw) = evidence();
    let rows = raw.public_ledger.get_mut(B).unwrap();
    rows.push(rows[0].clone());
    assert_eq!(
        reconcile(&policy, &raw).unwrap().slots[0].rejection,
        Some(Rejection::DuplicateLedgerPayment)
    );
}

#[test]
fn rate_gaps_are_explicit_and_a_witness_must_be_distinct() {
    let (mut policy, mut raw) = evidence();
    raw.last_slot_ms += 3_600_000;
    let audit = reconcile(&policy, &raw).unwrap();
    assert_eq!(audit.slots[1].rejection, Some(Rejection::MissingMarketRate));
    policy.public_witness_addresses[1] = A.into();
    assert!(reconcile(&policy, &raw).is_err());
}

#[test]
fn hip3_witnesses_match_the_full_coin_and_settlement_venue() {
    for (coin, venue) in [("xyz:NVDA", "trade_xyz"), ("io:NVDA", "entropy")] {
        let (mut policy, mut raw) = evidence();
        policy.coin = coin.into();
        raw.market_rates[0].coin = coin.into();
        for row in raw.public_ledger.values_mut().flatten() {
            row.delta.coin = coin.into();
        }
        assert_eq!(policy.venue_id().unwrap(), venue);
        assert_eq!(
            reconcile(&policy, &raw)
                .unwrap()
                .witnessed_settlements
                .len(),
            1
        );
        raw.public_ledger.get_mut(B).unwrap()[0].delta.coin = "NVDA".into();
        assert_eq!(
            reconcile(&policy, &raw).unwrap().slots[0].rejection,
            Some(Rejection::TooFewWitnesses)
        );
    }
    let (mut policy, _) = evidence();
    for coin in ["xyz:", ":NVDA", "xyz:io:NVDA", "other:NVDA"] {
        policy.coin = coin.into();
        assert!(policy.venue_id().is_err());
    }
}

#[test]
fn quantized_zero_dust_witness_does_not_veto_consistent_nonzero_witnesses() {
    // Reproduces the 2026-12-29 11:00Z xyz:META slot (rate=3.77e-8) using synthetic addresses:
    // a tiny -0.019 position quantized to 0.0 USDC within 1e-6 tolerance must not abort 5 whales.
    const W0: &str = "0x1111111111111111111111111111111111111111";
    const W1: &str = "0x2222222222222222222222222222222222222222";
    const W2: &str = "0x3333333333333333333333333333333333333333";
    const W3: &str = "0x4444444444444444444444444444444444444444";
    const W4: &str = "0x5555555555555555555555555555555555555555";
    const W5: &str = "0x6666666666666666666666666666666666666666";

    let rate = decimal("0.0000000377");
    let time = SLOT + 1;
    let ev = |usdc, szi| LedgerEvent {
        time,
        hash: None,
        delta: LedgerDelta {
            kind: "funding".into(),
            coin: "xyz:META".into(),
            usdc: decimal(usdc),
            szi: decimal(szi),
            funding_rate: rate,
            n_samples: None,
        },
    };
    let policy = Policy {
        coin: "xyz:META".into(),
        schedule: FundingSchedule {
            interval_ms: 3_600_000,
            offset_ms: 0,
        },
        funding_guard_ms: 1_000,
        cash_tolerance_quote: decimal("0.000001"),
        min_witnesses: 2,
        public_witness_addresses: vec![
            W0.into(),
            W1.into(),
            W2.into(),
            W3.into(),
            W4.into(),
            W5.into(),
        ],
    };
    let raw = RawEvidence {
        first_slot_ms: SLOT,
        last_slot_ms: SLOT,
        market_rates: vec![MarketRate {
            coin: "xyz:META".into(),
            time,
            funding_rate: rate,
            premium: None,
        }],
        public_ledger: BTreeMap::from([
            (W0.into(), vec![ev("0.0", "-0.019")]),
            (W1.into(), vec![ev("-0.00007", "2.592")]),
            (W2.into(), vec![ev("-0.018406", "672.29")]),
            (W3.into(), vec![ev("0.029727", "-1085.771")]),
            (W4.into(), vec![ev("0.000286", "-10.47")]),
            (W5.into(), vec![ev("-0.017301", "631.918")]),
        ]),
    };

    let audit = reconcile(&policy, &raw).unwrap();
    assert_eq!(audit.slots[0].rejection, None);
    // Dust zero-cash witness constrains bounds but does not increment nonzero witness quorum.
    assert_eq!(audit.slots[0].witnesses, 5);
    assert_eq!(audit.witnessed_settlements.len(), 1);
    let s = audit.witnessed_settlements[0];
    assert!(s.long_cash_low_per_base < decimal("-0.000027"));
    assert!(s.long_cash_high_per_base > decimal("-0.000028"));

    // Two dust zero-cash wallets alone CANNOT satisfy min_witnesses when rate != 0.
    let mut dust_only = raw.clone();
    dust_only.public_ledger = BTreeMap::from([
        (W0.into(), vec![ev("0.0", "-0.019")]),
        (W1.into(), vec![ev("0.0", "0.020")]),
        (W2.into(), vec![]),
        (W3.into(), vec![]),
        (W4.into(), vec![]),
        (W5.into(), vec![]),
    ]);
    assert_eq!(
        reconcile(&policy, &dust_only).unwrap().slots[0].rejection,
        Some(Rejection::TooFewWitnesses)
    );

    // A large false-zero receipt (szi=1000, usdc=0.0) still fails closed as InconsistentCashBounds.
    let mut bad_zero = raw.clone();
    bad_zero
        .public_ledger
        .insert(W0.into(), vec![ev("0.0", "1000")]);
    assert_eq!(
        reconcile(&policy, &bad_zero).unwrap().slots[0].rejection,
        Some(Rejection::InconsistentCashBounds)
    );

    // Nonzero opposite-sign cash still rejects immediately as InconsistentLedgerPayment.
    let mut wrong_sign = raw.clone();
    wrong_sign
        .public_ledger
        .insert(W0.into(), vec![ev("-0.000001", "-0.019")]);
    assert_eq!(
        reconcile(&policy, &wrong_sign).unwrap().slots[0].rejection,
        Some(Rejection::InconsistentLedgerPayment)
    );

    // Sub-0.5e-28 nonzero opposite-sign cash must NOT bypass sign checks via Decimal::checked_div
    // underflow (Orbit Carbon Falsification 3), and negative tolerance must fail closed.
    let mut underflow_wrong_sign = raw;
    let tiny_pos_cash = Decimal::from_parts(1, 0, 0, false, 28); // +1e-28 USDC
    underflow_wrong_sign.public_ledger.insert(
        W0.into(),
        vec![LedgerEvent {
            time,
            hash: None,
            delta: LedgerDelta {
                kind: "funding".into(),
                coin: "xyz:META".into(),
                usdc: tiny_pos_cash,
                szi: decimal("10"),
                funding_rate: rate,
                n_samples: None,
            },
        }],
    );
    assert_eq!(
        reconcile(&policy, &underflow_wrong_sign).unwrap().slots[0].rejection,
        Some(Rejection::InconsistentLedgerPayment)
    );
    assert_eq!(
        cash_bounds(
            decimal("10"),
            tiny_pos_cash,
            decimal("0.0001"),
            decimal("0.000001")
        ),
        None
    );
    assert_eq!(
        cash_bounds(
            decimal("10"),
            decimal("-0.001"),
            decimal("0.0001"),
            decimal("-0.000001")
        ),
        None
    );
}
