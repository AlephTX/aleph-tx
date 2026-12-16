use super::*;

fn mk_book(source_ms: u64, receipt_ms: u64, bid_cents: i64, ask_cents: i64) -> NormalizedLegBook {
    NormalizedLegBook::from_l1(
        source_ms,
        receipt_ms,
        Decimal::new(bid_cents, 2),
        Decimal::TEN,
        Decimal::new(ask_cents, 2),
        Decimal::TEN,
    )
    .unwrap()
}

fn test_core_cfg() -> BasisCoreConfig {
    BasisCoreConfig {
        primary_venue_id: "tradexyz".to_owned(),
        hedge_venue_id: "entropy".to_owned(),
        entry_bp: 5.0,
        exit_bp: 0.0,
        max_entry_bp: 80.0,
        persist_ms: 0,
        post_trade_refresh_lock: false,
        clip_usd: 20.0,
        max_notional_usd: 20.0,
        max_order_usd: 20.0,
        max_total_notional_usd: 20.0,
        ladder_floor_frac: 1.0,
        ladder_scale_bps: 0.0,
        ladder_convex_power: 1.0,
        max_hold_ms: 60_000,
        max_primary_book_age_ms: 5_000,
        max_hedge_book_age_ms: 5_000,
        max_venue_clock_skew_ms: 250,
        slippage_bps: 10.0,
        max_oracle_divergence_bps: 0.0,
        require_reference_oracle_for_entry: false,
        residual_policy: Default::default(),
        adl_delta_breaker: Default::default(),
        kalman_basis: None,
        funding_settlement: Default::default(),
        multi_oracle: None,
        latency_budget: Default::default(),
        spread_cost_entry_coeff: 0.0,
        primary_entry_fee_bps: 0.0,
        primary_exit_fee_bps: 0.0,
        hedge_entry_fee_bps: 0.0,
        hedge_exit_fee_bps: 0.0,
        fee_rebate_bps: 0.0,
        take_fraction: 0.5,
        session_bands: None,
        toxicity_guard: Default::default(),
    }
}

#[test]
fn trusted_hedge_valuation_enforces_monotonic_timestamps_and_conservative_same_ms() {
    let cfg = test_core_cfg();
    let mut state = LegQuoteState::default();
    let mut last = TrustedMidQuote::default();

    // 1) Initial trusted quote sets mid and both freshness/order watermarks.
    assert_eq!(
        record_trusted_hedge_quote(
            &cfg,
            10_000,
            &mk_book(10_000, 10_000, 10020, 10022),
            &mut state,
            &mut last,
        ),
        LegQuoteOrder::Fresh {
            effective_receipt_ms: 10_000
        }
    );
    assert!((last.mid_px - 100.21).abs() < 1e-9);
    assert_eq!((last.source_ms, last.receipt_ms), (10_000, 10_000));
    assert_eq!(state.max_receipt_ms, 10_000);

    // 2) Regressed source_ms (lower OR higher price) is ignored and never renews receipt_ms or max_receipt_ms.
    assert_eq!(
        record_trusted_hedge_quote(
            &cfg,
            10_500,
            &mk_book(9_000, 10_500, 8000, 8002),
            &mut state,
            &mut last,
        ),
        LegQuoteOrder::TimeRegressed
    );
    assert!((last.mid_px - 100.21).abs() < 1e-9);
    assert_eq!((last.source_ms, last.receipt_ms), (10_000, 10_000));
    assert_eq!(state.max_receipt_ms, 10_000);
    assert_eq!(
        record_trusted_hedge_quote(
            &cfg,
            10_500,
            &mk_book(9_500, 10_500, 12000, 12002),
            &mut state,
            &mut last,
        ),
        LegQuoteOrder::TimeRegressed
    );
    assert!((last.mid_px - 100.21).abs() < 1e-9);
    assert_eq!((last.source_ms, last.receipt_ms), (10_000, 10_000));

    // 3) Regressed receipt_ms is ignored even if source_ms advanced.
    assert_eq!(
        record_trusted_hedge_quote(
            &cfg,
            10_500,
            &mk_book(10_200, 9_999, 8000, 8002),
            &mut state,
            &mut last,
        ),
        LegQuoteOrder::TimeRegressed
    );
    assert!((last.mid_px - 100.21).abs() < 1e-9);
    assert_eq!((last.source_ms, last.receipt_ms), (10_000, 10_000));

    // 4) Same source_ms with identical content advances max_receipt_ms without extending valid receipt_ms.
    assert_eq!(
        record_trusted_hedge_quote(
            &cfg,
            10_550,
            &mk_book(10_000, 10_550, 10020, 10022),
            &mut state,
            &mut last,
        ),
        LegQuoteOrder::SameSourceDuplicate {
            effective_receipt_ms: 10_000
        }
    );
    assert_eq!((last.source_ms, last.receipt_ms), (10_000, 10_000));
    assert_eq!(state.max_receipt_ms, 10_550);

    // 5) Same source_ms with conflicting price keeps max(mid), advances max_receipt_ms, does NOT extend valid receipt_ms,
    //    and blocks any subsequent frame whose receipt_ms < max_receipt_ms (even with newer source_ms = 10_001!).
    assert_eq!(
        record_trusted_hedge_quote(
            &cfg,
            10_600,
            &mk_book(10_000, 10_600, 8000, 8002),
            &mut state,
            &mut last,
        ),
        LegQuoteOrder::SameSourceConflict
    );
    assert!((last.mid_px - 100.21).abs() < 1e-9);
    assert_eq!((last.source_ms, last.receipt_ms), (10_000, 10_000));
    assert_eq!(state.max_receipt_ms, 10_600);
    assert_eq!(
        record_trusted_hedge_quote(
            &cfg,
            10_700,
            &mk_book(10_000, 10_700, 11020, 11022),
            &mut state,
            &mut last,
        ),
        LegQuoteOrder::SameSourceConflict
    );
    assert!((last.mid_px - 110.21).abs() < 1e-9);
    assert_eq!((last.source_ms, last.receipt_ms), (10_000, 10_000));
    assert_eq!(state.max_receipt_ms, 10_700);
    // Frame C (Codex P1-2): source_ms = 10_001 > 10_000, receipt_ms = 10_650 < max_receipt_ms (10_700) -> REJECTED!
    assert_eq!(
        record_trusted_hedge_quote(
            &cfg,
            10_800,
            &mk_book(10_001, 10_650, 8000, 8002),
            &mut state,
            &mut last,
        ),
        LegQuoteOrder::TimeRegressed
    );
    assert!((last.mid_px - 110.21).abs() < 1e-9);
    assert_eq!((last.source_ms, last.receipt_ms), (10_000, 10_000));
    assert_eq!(state.max_receipt_ms, 10_700);

    // 6) Strictly newer source_ms with receipt_ms >= max_receipt_ms accepts legitimate drops and
    //    updates freshness window (including recovery after prior quote expires).
    assert_eq!(
        record_trusted_hedge_quote(
            &cfg,
            16_000,
            &mk_book(16_000, 16_000, 8000, 8002),
            &mut state,
            &mut last,
        ),
        LegQuoteOrder::Fresh {
            effective_receipt_ms: 16_000
        }
    );
    assert!((last.mid_px - 80.01).abs() < 1e-9);
    assert_eq!((last.source_ms, last.receipt_ms), (16_000, 16_000));
    assert_eq!(state.max_receipt_ms, 16_000);
}

#[test]
fn traded_unwind_pin_preserves_original_receipt_without_poisoning_lower_clean_sources() {
    let cfg = test_core_cfg();
    let mut state = LegQuoteState::default();
    let mut last = TrustedMidQuote::default();

    // Base quote A at source=10_400, rx=10_400.
    assert_eq!(
        record_trusted_hedge_quote(
            &cfg,
            10_400,
            &mk_book(10_400, 10_400, 10000, 10002),
            &mut state,
            &mut last,
        ),
        LegQuoteOrder::Fresh {
            effective_receipt_ms: 10_400
        }
    );

    // Pin future-skewed traded unwind B (source=10_900, rx=10_500): self.source_ms stays 10_400.
    state.pin_traded_unwind_book(&mk_book(10_900, 10_500, 10010, 10012));
    assert_eq!(state.source_ms, 10_400);

    // Lower clean quote at source=10_450, rx=10_600 STILL succeeds as Fresh (zero poisoning!),
    // while retaining the pin for 10_900.
    assert_eq!(
        record_trusted_hedge_quote(
            &cfg,
            10_600,
            &mk_book(10_450, 10_600, 10004, 10006),
            &mut state,
            &mut last,
        ),
        LegQuoteOrder::Fresh {
            effective_receipt_ms: 10_600
        }
    );
    assert_eq!((last.source_ms, last.receipt_ms), (10_450, 10_600));

    // Re-polling pinned B at now=10_700 with refreshed receipt_ms=10_700 promotes pin as
    // SameSourceDuplicate with ORIGINAL effective_receipt_ms=10_500 (never 10_700!), and does
    // NOT regress last_mid.receipt_ms (10_500 < 10_600).
    assert_eq!(
        record_trusted_hedge_quote(
            &cfg,
            10_700,
            &mk_book(10_900, 10_700, 10010, 10012),
            &mut state,
            &mut last,
        ),
        LegQuoteOrder::SameSourceDuplicate {
            effective_receipt_ms: 10_500
        }
    );
    assert_eq!(
        (
            state.source_ms,
            state.valid_receipt_ms,
            state.max_receipt_ms
        ),
        (10_900, 10_500, 10_700)
    );
    assert_eq!((last.source_ms, last.receipt_ms), (10_450, 10_600));

    // Direct promotion without intermediate frame DOES update last_mid while preserving original rx=10_500.
    let mut s2 = LegQuoteState::default();
    let mut l2 = TrustedMidQuote::default();
    assert_eq!(
        record_trusted_hedge_quote(
            &cfg,
            10_400,
            &mk_book(10_400, 10_400, 10000, 10002),
            &mut s2,
            &mut l2,
        ),
        LegQuoteOrder::Fresh {
            effective_receipt_ms: 10_400
        }
    );
    s2.pin_traded_unwind_book(&mk_book(10_900, 10_500, 10050, 10052));
    assert_eq!(
        record_trusted_hedge_quote(
            &cfg,
            10_700,
            &mk_book(10_900, 10_700, 10050, 10052),
            &mut s2,
            &mut l2,
        ),
        LegQuoteOrder::SameSourceDuplicate {
            effective_receipt_ms: 10_500
        }
    );
    assert!((l2.mid_px - 100.51).abs() < 1e-9);
    assert_eq!((l2.source_ms, l2.receipt_ms), (10_900, 10_500));

    // Conflicting re-poll of pinned frame returns SameSourceConflict without extending receipt_ms.
    let mut s3 = LegQuoteState::default();
    let mut l3 = TrustedMidQuote::default();
    s3.pin_traded_unwind_book(&mk_book(10_900, 10_500, 10050, 10052));
    // Regressed receipt (< pin.max_receipt_ms) is rejected without consuming pin.
    assert_eq!(
        record_trusted_hedge_quote(
            &cfg,
            10_700,
            &mk_book(10_900, 10_499, 10050, 10052),
            &mut s3,
            &mut l3,
        ),
        LegQuoteOrder::TimeRegressed
    );
    assert_eq!(
        record_trusted_hedge_quote(
            &cfg,
            10_700,
            &mk_book(10_900, 10_700, 10080, 10082),
            &mut s3,
            &mut l3,
        ),
        LegQuoteOrder::SameSourceConflict
    );
}

#[test]
fn multiple_traded_unwind_pins_preserve_all_future_sources_and_prune_on_advance() {
    let cfg = test_core_cfg();
    let mut state = LegQuoteState::default();
    let mut last = TrustedMidQuote::default();

    assert_eq!(
        record_trusted_hedge_quote(
            &cfg,
            10_400,
            &mk_book(10_400, 10_400, 10000, 10002),
            &mut state,
            &mut last,
        ),
        LegQuoteOrder::Fresh {
            effective_receipt_ms: 10_400
        }
    );

    // Zero receipt/source pins are ignored cleanly.
    let mut zero_rx = mk_book(11_300, 10_500, 10001, 10003);
    zero_rx.receipt_ms = 0;
    let mut zero_src = mk_book(11_300, 10_500, 10001, 10003);
    zero_src.source_ms = 0;
    state.pin_traded_unwind_book(&zero_rx);
    state.pin_traded_unwind_book(&zero_src);
    assert!(state.traded_pins.is_empty());

    // Pin two ascending future-skewed unwind books (11_300 then 11_700) plus an out-of-order
    // middle pin (11_500): NONE may overwrite another.
    state.pin_traded_unwind_book(&mk_book(11_300, 10_500, 10010, 10012));
    state.pin_traded_unwind_book(&mk_book(11_700, 11_050, 10020, 10022));
    state.pin_traded_unwind_book(&mk_book(11_500, 11_100, 10015, 10017));
    assert_eq!(state.traded_pins.len(), 3);

    // Promoting the earliest pin (11_300) preserves original effective_receipt_ms=10_500
    // and keeps higher pins (11_500, 11_700) intact.
    assert_eq!(
        record_trusted_hedge_quote(
            &cfg,
            11_500,
            &mk_book(11_300, 11_500, 10010, 10012),
            &mut state,
            &mut last,
        ),
        LegQuoteOrder::SameSourceDuplicate {
            effective_receipt_ms: 10_500
        }
    );
    assert_eq!(state.source_ms, 11_300);
    assert_eq!(state.traded_pins.len(), 2);

    // Advancing via a clean quote (11_600) prunes passed pin (11_500) while keeping 11_700.
    assert_eq!(
        record_trusted_hedge_quote(
            &cfg,
            11_600,
            &mk_book(11_600, 11_600, 10018, 10020),
            &mut state,
            &mut last,
        ),
        LegQuoteOrder::Fresh {
            effective_receipt_ms: 11_600
        }
    );
    assert_eq!(state.traded_pins.len(), 1);
    assert!(state.traded_pins.contains_key(&11_700));
    // Re-polling pruned 11_500 is now rejected as TimeRegressed (< 11_600).
    assert_eq!(
        record_trusted_hedge_quote(
            &cfg,
            11_650,
            &mk_book(11_500, 11_650, 10015, 10017),
            &mut state,
            &mut last,
        ),
        LegQuoteOrder::TimeRegressed
    );

    // Re-polling surviving 11_700 still hits its original pin (effective_receipt_ms=11_050)
    // and leaves traded_pins empty afterward.
    assert_eq!(
        record_trusted_hedge_quote(
            &cfg,
            11_750,
            &mk_book(11_700, 11_750, 10020, 10022),
            &mut state,
            &mut last,
        ),
        LegQuoteOrder::SameSourceDuplicate {
            effective_receipt_ms: 11_050
        }
    );
    assert!(state.traded_pins.is_empty());

    // Duplicate-source unwind with conflicting content marks the pin conflicted while preserving
    // the earliest valid_receipt_ms and highest max_receipt_ms.
    let mut s_dup = LegQuoteState::default();
    let mut l_dup = TrustedMidQuote::default();
    s_dup.pin_traded_unwind_book(&mk_book(12_000, 11_200, 10010, 10012));
    s_dup.pin_traded_unwind_book(&mk_book(12_000, 11_100, 10030, 10032));
    assert_eq!(
        record_trusted_hedge_quote(
            &cfg,
            11_900,
            &mk_book(12_000, 11_199, 10010, 10012),
            &mut s_dup,
            &mut l_dup,
        ),
        LegQuoteOrder::TimeRegressed
    );
    assert_eq!(
        record_trusted_hedge_quote(
            &cfg,
            11_900,
            &mk_book(12_000, 11_900, 10010, 10012),
            &mut s_dup,
            &mut l_dup,
        ),
        LegQuoteOrder::SameSourceConflict
    );
    assert_eq!(s_dup.valid_receipt_ms, 11_100);
    assert!(s_dup.traded_pins.is_empty());
}
