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
    assert!((last.mid_px - 100.11).abs() < 1e-9);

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

#[test]
fn traded_pins_prefix_prune_cap_and_fail_closed_overflow_self_heal() {
    let cfg = test_core_cfg();
    let base = 1_800_000_000_000_u64;
    let future = base + 86_400_000;

    for n in [1_u64, 16, MAX_TRADED_SOURCE_PINS as u64, 256, 1_024] {
        let mut book_order = BookOrderState::default();
        assert_eq!(
            record_trusted_hedge_quote(
                &cfg,
                base,
                &mk_book(base, base, 10020, 10022),
                &mut book_order.hedge_quote,
                &mut book_order.last_mid,
            ),
            LegQuoteOrder::Fresh {
                effective_receipt_ms: base
            }
        );
        for i in 0..n {
            let t = base + 10_000 * (i + 1);
            let b = mk_book(future + i, t, 10000, 10002);
            assert_eq!(
                book_order.hedge_quote.observe(false, &b),
                LegQuoteOrder::InvalidBook
            );
            book_order.hedge_quote.pin_traded_unwind_book(&b);
            assert!(matches!(
                book_order
                    .hedge_quote
                    .observe(true, &mk_book(t + 1, t + 1, 10000, 10002)),
                LegQuoteOrder::Fresh { .. }
            ));
        }
        let expected_kept = (n as usize).min(MAX_TRADED_SOURCE_PINS);
        assert_eq!(book_order.hedge_quote.traded_pins.len(), expected_kept);
        assert_eq!(
            book_order.hedge_quote.has_pin_overflow(),
            n as usize > MAX_TRADED_SOURCE_PINS
        );
        // Zero silent eviction: every retained pin in the first MAX_TRADED_SOURCE_PINS stays intact.
        for i in 0..expected_kept as u64 {
            assert!(
                book_order
                    .hedge_quote
                    .traded_pins
                    .contains_key(&(future + i))
            );
        }

        // Half-day advance keeps un-passed pins and overflow state intact.
        let t_mid = base + 43_200_000;
        let adm_mid = admit_raw_books(
            &cfg,
            t_mid,
            &mk_book(t_mid, t_mid, 10000, 10002),
            &mk_book(t_mid, t_mid, 8000, 8002),
            &mut book_order,
        );
        assert_eq!(book_order.hedge_quote.traded_pins.len(), expected_kept);
        if n as usize > MAX_TRADED_SOURCE_PINS {
            assert_eq!(
                adm_mid.entry_block_reason,
                Some("hedge_book_pin_capacity_exceeded")
            );
            assert!(adm_mid.exit_refresh_quotes_ordered);
            assert!(!adm_mid.hedge_quote_blocked);
            // Overflow never lowers last_mid or extends last_mid.receipt_ms.
            assert!((book_order.last_mid.mid_px - 100.21).abs() < 1e-9);
            assert_eq!(book_order.last_mid.receipt_ms, base);

            // Re-polling the exact overflowed max source_ms blocks both entry AND non-timeout exit refresh!
            let t_exact = future + n - 1;
            let adm_exact = admit_raw_books(
                &cfg,
                t_exact,
                &mk_book(t_exact, t_exact, 10000, 10002),
                &mk_book(t_exact, t_exact, 8000, 8002),
                &mut book_order,
            );
            assert!(book_order.hedge_quote.traded_pins.is_empty());
            assert!(book_order.hedge_quote.has_pin_overflow());
            assert_eq!(
                adm_exact.entry_block_reason,
                Some("hedge_book_pin_capacity_exceeded")
            );
            assert!(!adm_exact.exit_refresh_quotes_ordered);
            assert!(adm_exact.hedge_quote_blocked);
            assert!((book_order.last_mid.mid_px - 100.21).abs() < 1e-9);
        } else {
            assert_eq!(adm_mid.entry_block_reason, None);
        }

        // Advancing strictly past the highest pinned/overflowed source clears pins and self-heals.
        let t_pass = future + n + 1;
        let adm_pass = admit_raw_books(
            &cfg,
            t_pass,
            &mk_book(t_pass, t_pass, 10000, 10002),
            &mk_book(t_pass, t_pass, 9500, 9502),
            &mut book_order,
        );
        assert!(book_order.hedge_quote.traded_pins.is_empty());
        assert!(!book_order.hedge_quote.has_pin_overflow());
        assert_eq!(adm_pass.entry_block_reason, None);
        assert!(!adm_pass.hedge_quote_blocked);
        assert!((book_order.last_mid.mid_px - 95.01).abs() < 1e-9);
        assert_eq!(book_order.last_mid.receipt_ms, t_pass);
    }

    // Same-source TimeRegressed Hedge unwind with conflicting content marks same_source_conflicted,
    // tightens both hedge_quote.valid_receipt_ms AND last_mid.receipt_ms, and conservatively raises
    // last_mid.mid_px without lowering max_receipt_ms or allowing a lower BBO to drop valuation.
    let mut bo = BookOrderState::default();
    assert_eq!(
        record_trusted_hedge_quote(
            &cfg,
            10_400,
            &mk_book(10_300, 10_400, 10000, 10002),
            &mut bo.hedge_quote,
            &mut bo.last_mid,
        ),
        LegQuoteOrder::Fresh {
            effective_receipt_ms: 10_400
        }
    );
    let b_higher = mk_book(10_300, 10_380, 10500, 10502);
    assert_eq!(
        record_trusted_hedge_quote(
            &cfg,
            10_500,
            &b_higher,
            &mut bo.hedge_quote,
            &mut bo.last_mid
        ),
        LegQuoteOrder::TimeRegressed
    );
    bo.pin_traded_hedge_unwind_book(&b_higher);
    assert_eq!(
        (
            bo.hedge_quote.valid_receipt_ms,
            bo.hedge_quote.max_receipt_ms
        ),
        (10_380, 10_400)
    );
    assert_eq!(bo.last_mid.receipt_ms, 10_380);
    assert!((bo.last_mid.mid_px - 105.01).abs() < 1e-9);
    // Lower conflicting same-source unwind tightens receipt_ms further without dropping mid_px.
    bo.pin_traded_hedge_unwind_book(&mk_book(10_300, 10_370, 8000, 8002));
    assert_eq!(bo.last_mid.receipt_ms, 10_370);
    assert!((bo.last_mid.mid_px - 105.01).abs() < 1e-9);
    assert_eq!(
        record_trusted_hedge_quote(
            &cfg,
            10_600,
            &mk_book(10_300, 10_600, 10000, 10002),
            &mut bo.hedge_quote,
            &mut bo.last_mid,
        ),
        LegQuoteOrder::SameSourceConflict
    );
}

#[test]
fn pin_overflow_same_source_duplicate_promotion_never_downgrades_last_mid() {
    let cfg = test_core_cfg();
    let mut bo = BookOrderState::default();
    assert_eq!(
        record_trusted_hedge_quote(
            &cfg,
            10_000,
            &mk_book(10_000, 10_000, 11000, 11002),
            &mut bo.hedge_quote,
            &mut bo.last_mid,
        ),
        LegQuoteOrder::Fresh {
            effective_receipt_ms: 10_000
        }
    );
    // Fill 64 pins (11_000..11_063); Pin #63 (11_063) dips to 80.01.
    for i in 0..MAX_TRADED_SOURCE_PINS as u64 {
        let (bid, ask) = if i == (MAX_TRADED_SOURCE_PINS as u64 - 1) {
            (8000, 8002)
        } else {
            (11000, 11002)
        };
        bo.pin_traded_hedge_unwind_book(&mk_book(11_000 + i, 10_100 + i * 8, bid, ask));
    }
    // 65th unwind overflows at 11_064 with rebound 120.01 -> min=11_064, max=11_064.
    bo.pin_traded_hedge_unwind_book(&mk_book(11_064, 10_640, 12000, 12002));
    assert!(bo.hedge_quote.has_pin_overflow());
    // Higher fresh quote at 10_700 conservatively raises last_mid.mid_px to 120.01 without moving rx.
    assert!(matches!(
        record_trusted_hedge_quote(
            &cfg,
            10_700,
            &mk_book(10_700, 10_700, 12000, 12002),
            &mut bo.hedge_quote,
            &mut bo.last_mid,
        ),
        LegQuoteOrder::Fresh { .. }
    ));
    assert!((bo.last_mid.mid_px - 120.01).abs() < 1e-9);
    assert_eq!(
        (bo.last_mid.source_ms, bo.last_mid.receipt_ms),
        (10_000, 10_000)
    );

    // Re-poll Pin #63 (source=11_063 <= 11_064, mid=80.01): promotes as SameSourceDuplicate while
    // overflow stays active, MUST NOT lower last_mid.mid_px or extend last_mid.receipt_ms!
    let expected_rx = 10_100 + (MAX_TRADED_SOURCE_PINS as u64 - 1) * 8;
    assert_eq!(
        record_trusted_hedge_quote(
            &cfg,
            10_900,
            &mk_book(11_063, 10_900, 8000, 8002),
            &mut bo.hedge_quote,
            &mut bo.last_mid,
        ),
        LegQuoteOrder::SameSourceDuplicate {
            effective_receipt_ms: expected_rx
        }
    );
    assert!(bo.hedge_quote.has_pin_overflow());
    assert!((bo.last_mid.mid_px - 120.01).abs() < 1e-9);
    assert_eq!(
        (bo.last_mid.source_ms, bo.last_mid.receipt_ms),
        (10_000, 10_000)
    );
}

#[test]
fn future_source_invalid_book_hedge_fill_with_earlier_receipt_heals_on_repoll() {
    let cfg = test_core_cfg(); // max_venue_clock_skew_ms = 250
    for fill_rx in [10_450_u64, 10_380] {
        let mut bo = BookOrderState::default();
        assert_eq!(
            record_trusted_hedge_quote(
                &cfg,
                10_400,
                &mk_book(10_300, 10_400, 10000, 10002),
                &mut bo.hedge_quote,
                &mut bo.last_mid,
            ),
            LegQuoteOrder::Fresh {
                effective_receipt_ms: 10_400
            }
        );

        // Future-skewed source_ms=10_800 (> 10_500 + 250 -> InvalidBook) with 0 < rx < exec_ms=10_500.
        let b = mk_book(10_800, fill_rx, 11000, 11002);
        let ord =
            record_trusted_hedge_quote(&cfg, 10_500, &b, &mut bo.hedge_quote, &mut bo.last_mid);
        assert_eq!(ord, LegQuoteOrder::InvalidBook);
        let (mut p_rx, mut h_rx) = (10_400, 10_400);
        bo.record_traded_book(LegRole::Hedge, &b, ord, 10_500, &mut p_rx, &mut h_rx);
        bo.constrain_hedge_valuation_from_fill(
            LegRole::Hedge,
            &b,
            ord,
            10_500,
            Some(Decimal::new(11002, 2)),
        );
        assert!(bo.last_mid.valid_window(&cfg).is_none());
        assert!((bo.last_mid.mid_px - 110.02).abs() < 1e-9);

        // Pre-fill duplicate A (source=10_300, eff_rx=10_400) MUST NOT clear unverified gate.
        assert_eq!(
            record_trusted_hedge_quote(
                &cfg,
                10_550,
                &mk_book(10_300, 10_550, 10000, 10002),
                &mut bo.hedge_quote,
                &mut bo.last_mid,
            ),
            LegQuoteOrder::SameSourceDuplicate {
                effective_receipt_ms: 10_400
            }
        );
        assert!(bo.last_mid.valid_window(&cfg).is_none());

        // At now=10_600 (10_600 + 250 >= 10_800), clean re-poll of `b` promotes the exact pinned
        // source and heals `valid_window()` without extending receipt_ms beyond its real value.
        let mut b_repoll = b.clone();
        b_repoll.receipt_ms = 10_600;
        assert_eq!(
            record_trusted_hedge_quote(
                &cfg,
                10_600,
                &b_repoll,
                &mut bo.hedge_quote,
                &mut bo.last_mid,
            ),
            LegQuoteOrder::SameSourceDuplicate {
                effective_receipt_ms: fill_rx
            }
        );
        assert!(
            bo.last_mid.valid_window(&cfg).is_some(),
            "fill_rx={fill_rx}: valid re-poll of pinned future-source fill must heal valid_window"
        );
        assert!(bo.last_mid.mid_px >= 110.01 - 1e-9);
        if fill_rx >= 10_400 {
            assert_eq!(
                (bo.last_mid.source_ms, bo.last_mid.receipt_ms),
                (10_800, fill_rx)
            );
        } else {
            assert_eq!(
                (bo.last_mid.source_ms, bo.last_mid.receipt_ms),
                (10_300, 10_400)
            );
            assert!((bo.last_mid.mid_px - 110.02).abs() < 1e-9);
        }
    }
}
