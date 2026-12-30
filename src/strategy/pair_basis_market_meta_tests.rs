use super::*;
use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
use crate::runtime::venue_port::{VenueKind, VenueMarketSpec};
use crate::strategy::kalman_basis::SessionRegime;
use crate::strategy::pair_basis::{
    FxQuote, PairBasisConfig, PairBasisCoordinator, PairStepOutcome, test_support,
};
use std::str::FromStr;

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

fn mk_book(ts: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    test_support::test_book_sz(ts, bid, "50", ask, "50")
}

#[test]
fn funding_join_fails_closed_on_missing_stale_future_or_expired_leg() {
    let now = 1_700_000_000_000_u64;
    let fresh_p = VenueLegFundingSample {
        rate_bps_per_period: 5.0,
        period_ms: 3_600_000,
        next_settlement_ms: now + 60_000,
        sampled_at_ms: now - 1_000,
    };
    let fresh_h = VenueLegFundingSample {
        rate_bps_per_period: 2.0,
        period_ms: 3_600_000,
        next_settlement_ms: now + 60_000,
        sampled_at_ms: now - 1_000,
    };
    // Missing hedge MUST NOT fabricate hedge=0.0!
    assert_eq!(
        join_leg_funding_samples(Some(fresh_p), None, now, 120_000, 5_000),
        None
    );
    assert_eq!(
        join_leg_funding_samples(None, Some(fresh_h), now, 120_000, 5_000),
        None
    );
    // Stale hedge rejected.
    let stale_h = VenueLegFundingSample {
        sampled_at_ms: now - 120_001,
        ..fresh_h
    };
    assert_eq!(
        join_leg_funding_samples(Some(fresh_p), Some(stale_h), now, 120_000, 5_000),
        None
    );
    // Future-sampled leg rejected.
    let future_p = VenueLegFundingSample {
        sampled_at_ms: now + 1,
        ..fresh_p
    };
    assert_eq!(
        join_leg_funding_samples(Some(future_p), Some(fresh_h), now, 120_000, 5_000),
        None
    );
    // Already-past settlement timestamp rejected.
    let expired_h = VenueLegFundingSample {
        next_settlement_ms: now - 1,
        ..fresh_h
    };
    assert_eq!(
        join_leg_funding_samples(Some(fresh_p), Some(expired_h), now, 120_000, 5_000),
        None
    );
    // Synchronous pair succeeds with exact carry and daily rates.
    let joined = join_leg_funding_samples(Some(fresh_p), Some(fresh_h), now, 120_000, 5_000)
        .expect("both fresh legs must join");
    assert!(joined.carry_rates_synchronous);
    assert_eq!(joined.next_settlement_ms, now + 60_000);
    assert!((joined.primary_funding_bps_per_period - 5.0).abs() < 1e-12);
    assert!((joined.hedge_funding_bps_per_period - 2.0).abs() < 1e-12);
    assert!((joined.primary_daily_carry_bps.unwrap() - 120.0).abs() < 1e-9);
    assert!((joined.hedge_daily_carry_bps.unwrap() - 48.0).abs() < 1e-9);
}

#[test]
fn funding_join_handles_asynchronous_and_heterogeneous_settlement_clocks() {
    let now = 1_700_000_000_000_u64;
    let cfg = FundingSettlementConfig {
        enabled: true,
        pre_settlement_blackout_ms: 120_000,
        adverse_funding_block_bps: 0.5,
        funding_exit_weight: 0.5,
        max_exit_bp_adjust: 5.0,
        ..Default::default()
    };

    // Case 1: Primary 1h (+2 bps/h = +48/day) settles in 60s; Hedge 8h (+16 bps/8h = +48/day)
    // settles in 4h. Imminent blackout cashflow is ONLY primary (-2 bps for long pair), while
    // normalized ongoing daily carry differential is 0.0 -> exit adjustment = 0.0!
    let p_1h = VenueLegFundingSample {
        rate_bps_per_period: 2.0,
        period_ms: 3_600_000,
        next_settlement_ms: now + 60_000,
        sampled_at_ms: now - 500,
    };
    let h_8h_later = VenueLegFundingSample {
        rate_bps_per_period: 16.0,
        period_ms: 28_800_000,
        next_settlement_ms: now + 14_400_000,
        sampled_at_ms: now - 500,
    };
    let async_fc =
        join_leg_funding_samples(Some(p_1h), Some(h_8h_later), now, 120_000, 5_000).unwrap();
    assert!(!async_fc.carry_rates_synchronous);
    assert_eq!(async_fc.next_settlement_ms, now + 60_000);
    assert!((async_fc.primary_funding_bps_per_period - 2.0).abs() < 1e-12);
    assert_eq!(async_fc.hedge_funding_bps_per_period, 0.0);
    assert!(funding_exit_adjustment_bps(&cfg, Some(async_fc), 1).abs() < 1e-12);

    // Case 2: Both 1h (+2 bps/h = +48/day) and 8h (+16 bps/8h = +48/day) settle together at top of
    // hour: imminent cashflows both apply (+2 vs +16), yet carry_rates_synchronous=false so exit
    // adjustment STILL normalizes via daily carry (0.0 instead of bogus (16-2)*0.5 = +7.0!).
    let h_8h_same = VenueLegFundingSample {
        next_settlement_ms: now + 60_000,
        ..h_8h_later
    };
    let hetero_fc =
        join_leg_funding_samples(Some(p_1h), Some(h_8h_same), now, 120_000, 5_000).unwrap();
    assert!(!hetero_fc.carry_rates_synchronous);
    assert!((hetero_fc.primary_funding_bps_per_period - 2.0).abs() < 1e-12);
    assert!((hetero_fc.hedge_funding_bps_per_period - 16.0).abs() < 1e-12);
    assert!(funding_exit_adjustment_bps(&cfg, Some(hetero_fc), 1).abs() < 1e-12);

    // Case 3: Asymmetric daily carry (+48 vs +96 bps/day => +2 bps/h net for long pair) shifts exit
    // threshold by +1.0 bps at weight=0.5.
    let h_8h_rich = VenueLegFundingSample {
        rate_bps_per_period: 32.0,
        ..h_8h_later
    };
    let rich_fc =
        join_leg_funding_samples(Some(p_1h), Some(h_8h_rich), now, 120_000, 5_000).unwrap();
    assert!((funding_exit_adjustment_bps(&cfg, Some(rich_fc), 1) - 1.0).abs() < 1e-9);
    assert!((funding_exit_adjustment_bps(&cfg, Some(rich_fc), -1) + 1.0).abs() < 1e-9);
}

#[tokio::test]
async fn coordinator_enforces_two_leg_funding_blackout_and_missing_funding_while_exempting_exits() {
    let mut cfg: PairBasisConfig = test_support::test_cfg(
        "hl_xyz_funding_e2e",
        mk_spec(VenueKind::TradeXyz, "xyz:NVDA", "USDC"),
        mk_spec(VenueKind::Entropy, "io:NVDA", "USDC"),
    );
    cfg.max_order_usd = 50.0;
    cfg.market_meta.funding_settlement = FundingSettlementConfig {
        enabled: true,
        pre_settlement_blackout_ms: 120_000,
        adverse_funding_block_bps: 0.5,
        funding_exit_weight: 0.5,
        max_exit_bp_adjust: 5.0,
        ..Default::default()
    };
    cfg.market_meta.require_fresh_funding_for_entry = true;
    cfg.validate().unwrap();

    let p = SimVenuePort::new(cfg.primary.clone(), 200.0).unwrap();
    let h = SimVenuePort::new(cfg.hedge.clone(), 200.0).unwrap();
    let mut coord =
        PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 400.0, 20_000, None).unwrap();
    let t0 = 1_700_000_000_000_u64;

    // Books offer +20 bp long-pair edge (buy primary @ 100.00, sell hedge @ 100.20).
    p.set_book(mk_book(t0, "99.98", "100.00"));
    h.set_book(mk_book(t0, "100.20", "100.22"));

    // 1. Primary funding present, hedge funding missing -> MUST NOT fabricate hedge=0.0;
    //    blocks entry via funding_sample_missing_or_stale.
    p.set_funding_sample(Some(VenueLegFundingSample {
        rate_bps_per_period: 3.0,
        period_ms: 3_600_000,
        next_settlement_ms: t0 + 60_000,
        sampled_at_ms: t0 - 1_000,
    }));
    h.set_funding_sample(None);
    let missing = coord.step(t0, None, SessionRegime::UsRth).await.unwrap();
    assert!(
        matches!(missing, PairStepOutcome::Hold { ref reason } if reason == "funding_sample_missing_or_stale"),
        "expected missing funding block, got {missing:?}"
    );

    // 2. Both legs fresh, imminent settlement in 60s with adverse net carry for long pair:
    //    hedge (1.0) - primary (3.0) = -2.0 bps < -0.5 -> funding_blackout_adverse_carry.
    h.set_funding_sample(Some(VenueLegFundingSample {
        rate_bps_per_period: 1.0,
        period_ms: 3_600_000,
        next_settlement_ms: t0 + 60_000,
        sampled_at_ms: t0 - 1_000,
    }));
    let blocked = coord.step(t0, None, SessionRegime::UsRth).await.unwrap();
    assert!(
        matches!(blocked, PairStepOutcome::Hold { ref reason } if reason == "funding_blackout_adverse_carry"),
        "expected funding blackout, got {blocked:?}"
    );

    // 3. Flip hedge funding to +4.0 bps (net carry = +1.0 bps favorable) -> entry executes!
    h.set_funding_sample(Some(VenueLegFundingSample {
        rate_bps_per_period: 4.0,
        period_ms: 3_600_000,
        next_settlement_ms: t0 + 60_000,
        sampled_at_ms: t0 - 1_000,
    }));
    p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    let entered = coord.step(t0, None, SessionRegime::UsRth).await.unwrap();
    assert!(
        matches!(
            entered,
            PairStepOutcome::PairedExecuted { kind: "enter", .. }
        ),
        "{entered:?}"
    );

    // 4. Drop both funding feeds completely while holding open inventory -> exit MUST remain exempt!
    let t1 = t0 + 500;
    p.set_funding_sample(None);
    h.set_funding_sample(None);
    p.set_book(mk_book(t1, "100.30", "100.32"));
    h.set_book(mk_book(t1, "100.18", "100.20"));
    p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    let exited = coord.step(t1, None, SessionRegime::UsRth).await.unwrap();
    assert!(
        matches!(exited, PairStepOutcome::PairedExecuted { kind: "exit", .. }),
        "exit must never be blocked by missing funding: {exited:?}"
    );
}

#[tokio::test]
async fn coordinator_fx_scales_primary_oracle_and_checks_both_legs_and_multi_oracle() {
    let mut cfg: PairBasisConfig = test_support::test_cfg(
        "arcus_xyz_oracle_fx",
        mk_spec(VenueKind::Arcus, "NVDA-USD", "USDG"),
        mk_spec(VenueKind::TradeXyz, "xyz:NVDA", "USDC"),
    );
    cfg.max_order_usd = 50.0;
    cfg.cross_stablecoin_max_depeg_bps = 30.0;
    cfg.market_meta.max_oracle_divergence_bps = 25.0;
    cfg.market_meta.multi_oracle = Some(MultiOraclePolicy {
        min_sources: 2,
        max_oracle_age_ms: 5_000,
        max_future_skew_ms: 2_000,
        max_inter_source_spread_bps: 15.0,
    });
    cfg.validate().unwrap();

    let p = SimVenuePort::new(cfg.primary.clone(), 200.0).unwrap();
    let h = SimVenuePort::new(cfg.hedge.clone(), 200.0).unwrap();
    let mut coord =
        PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 400.0, 20_000, None).unwrap();
    let t0 = 1_700_000_000_000_u64;

    // Cross-stablecoin FX: USDG = $0.9975, USDC = $1.0000 -> primary_price_scale = 0.9975 (-25 bp).
    // Raw Arcus USDG book at ~100.25 USDG scales to ~100.00 USDC; hedge at 100.20 USDC (+20 bp edge).
    let fx = FxQuote::new(0.9975, 1.0, t0);
    p.set_book(mk_book(t0, "100.23", "100.25"));
    h.set_book(mk_book(t0, "100.20", "100.22"));

    // 1. If Arcus raw oracle is unscaled 100.00 USDG -> scales to 99.75 USDC (25 bp below HL 100.00
    //    USDC > 15 bp max_inter_source_spread_bps) -> MUST FAIL CLOSED!
    p.set_oracle_sample(Some(ReferenceOracleSample {
        source_id: "arcus".into(),
        price: dec("100.00"),
        source_ms: t0 - 200,
        receipt_ms: t0 - 200,
    }));
    h.set_oracle_sample(Some(ReferenceOracleSample {
        source_id: "hyperliquid:xyz".into(),
        price: dec("100.00"),
        source_ms: t0 - 200,
        receipt_ms: t0 - 200,
    }));
    let spread_fail = coord
        .step(t0, Some(fx), SessionRegime::UsRth)
        .await
        .unwrap();
    assert!(
        matches!(spread_fail, PairStepOutcome::Hold { ref reason } if reason == "multi_oracle_consensus_failed"),
        "expected multi_oracle_consensus_failed on 25bp FX-scaled oracle mismatch, got {spread_fail:?}"
    );

    // 2. Consistent raw Arcus USDG oracle (100.25 USDG * 0.9975 = 99.999375 USDC) matches HL 100.00
    //    USDC within 0.06 bp -> multi-oracle consensus passes AND entry executes!
    p.set_oracle_sample(Some(ReferenceOracleSample {
        source_id: "arcus".into(),
        price: dec("100.25"),
        source_ms: t0 - 200,
        receipt_ms: t0 - 200,
    }));
    p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    let ok = coord
        .step(t0, Some(fx), SessionRegime::UsRth)
        .await
        .unwrap();
    assert!(
        matches!(ok, PairStepOutcome::PairedExecuted { kind: "enter", .. }),
        "FX-scaled Arcus USDG oracle should match HL USDC oracle and allow entry: {ok:?}"
    );

    // 3. Open-position exit MUST remain exempt even if both oracles vanish completely.
    let t1 = t0 + 500;
    p.set_oracle_sample(None);
    h.set_oracle_sample(None);
    p.set_book(mk_book(t1, "100.60", "100.62"));
    h.set_book(mk_book(t1, "100.18", "100.20"));
    p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    let exited = coord
        .step(
            t1,
            Some(FxQuote::new(0.9975, 1.0, t1)),
            SessionRegime::UsRth,
        )
        .await
        .unwrap();
    assert!(
        matches!(exited, PairStepOutcome::PairedExecuted { kind: "exit", .. }),
        "exit must remain exempt from missing multi-oracle: {exited:?}"
    );
}

#[tokio::test]
async fn single_oracle_mode_catches_hedge_divergence_and_inter_oracle_conflict() {
    let mut cfg: PairBasisConfig = test_support::test_cfg(
        "single_oracle_dual_leg",
        mk_spec(VenueKind::TradeXyz, "xyz:NVDA", "USDC"),
        mk_spec(VenueKind::Entropy, "io:NVDA", "USDC"),
    );
    cfg.max_order_usd = 50.0;
    cfg.market_meta.max_oracle_divergence_bps = 25.0;
    cfg.market_meta.require_reference_oracle_for_entry = true;
    cfg.validate().unwrap();

    let p = SimVenuePort::new(cfg.primary.clone(), 200.0).unwrap();
    let h = SimVenuePort::new(cfg.hedge.clone(), 200.0).unwrap();
    let mut coord =
        PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 400.0, 20_000, None).unwrap();
    let t0 = 1_700_000_000_000_u64;

    // Case A: Primary book & primary oracle frozen at 100.00, while hedge book jumps to 100.50
    // (+50 bp > 25 bp limit) with hedge oracle None -> BasisCore MUST catch hedge_mid divergence!
    p.set_book(mk_book(t0, "99.99", "100.01"));
    h.set_book(mk_book(t0, "100.49", "100.51"));
    p.set_oracle_sample(Some(ReferenceOracleSample {
        source_id: "hyperliquid:xyz".into(),
        price: dec("100.00"),
        source_ms: t0 - 100,
        receipt_ms: t0 - 100,
    }));
    h.set_oracle_sample(None);
    let div_h = coord.step(t0, None, SessionRegime::UsRth).await.unwrap();
    assert!(
        matches!(div_h, PairStepOutcome::Hold { ref reason } if reason == "oracle_divergence_reduce_only"),
        "expected hedge divergence block, got {div_h:?}"
    );
    assert_eq!(coord.core().counters.oracle_blocked_entries, 1);

    // Case B: Books agree near 100.20, but primary oracle (100.00) and hedge oracle (100.40)
    // conflict by 40 bp (> 25 bp) -> MUST NOT mask conflict by blindly averaging to 100.20!
    let t1 = t0 + 100;
    p.set_book(mk_book(t1, "100.08", "100.10"));
    h.set_book(mk_book(t1, "100.30", "100.32"));
    p.set_oracle_sample(Some(ReferenceOracleSample {
        source_id: "hyperliquid:xyz".into(),
        price: dec("100.00"),
        source_ms: t1 - 100,
        receipt_ms: t1 - 100,
    }));
    h.set_oracle_sample(Some(ReferenceOracleSample {
        source_id: "hyperliquid:io".into(),
        price: dec("100.40"),
        source_ms: t1 - 100,
        receipt_ms: t1 - 100,
    }));
    let conflict = coord.step(t1, None, SessionRegime::UsRth).await.unwrap();
    assert!(
        matches!(conflict, PairStepOutcome::Hold { ref reason } if reason == "oracle_divergence_reduce_only"),
        "expected inter-oracle conflict block, got {conflict:?}"
    );
    assert_eq!(coord.core().counters.oracle_blocked_entries, 2);

    // Case C: Missing both oracles with require_reference_oracle_for_entry=true -> fails closed.
    let t2 = t1 + 100;
    p.set_book(mk_book(t2, "100.08", "100.10"));
    h.set_book(mk_book(t2, "100.30", "100.32"));
    p.set_oracle_sample(None);
    h.set_oracle_sample(None);
    let missing = coord.step(t2, None, SessionRegime::UsRth).await.unwrap();
    assert!(
        matches!(missing, PairStepOutcome::Hold { ref reason } if reason == "oracle_missing_reduce_only"),
        "expected oracle_missing_reduce_only, got {missing:?}"
    );
    assert_eq!(coord.core().counters.oracle_blocked_entries, 3);

    // Case D: Future-skewed oracle receipt fails closed and increments oracle_blocked_entries.
    let t3 = t2 + 100;
    p.set_book(mk_book(t3, "100.08", "100.10"));
    h.set_book(mk_book(t3, "100.30", "100.32"));
    p.set_oracle_sample(Some(ReferenceOracleSample {
        source_id: "hyperliquid:xyz".into(),
        price: dec("100.10"),
        source_ms: t3 + 5_000,
        receipt_ms: t3 + 5_000,
    }));
    let invalid = coord.step(t3, None, SessionRegime::UsRth).await.unwrap();
    assert!(
        matches!(invalid, PairStepOutcome::Hold { ref reason } if reason == "oracle_invalid_reduce_only"),
        "expected oracle_invalid_reduce_only, got {invalid:?}"
    );
    assert_eq!(coord.core().counters.oracle_blocked_entries, 4);
}

#[tokio::test]
async fn fx_block_takes_precedence_over_oracle_and_multi_oracle_guards_hedge_mid() {
    let mut cfg: PairBasisConfig = test_support::test_cfg(
        "arcus_xyz_fx_vs_oracle",
        mk_spec(VenueKind::Arcus, "NVDA-USD", "USDG"),
        mk_spec(VenueKind::TradeXyz, "xyz:NVDA", "USDC"),
    );
    cfg.max_order_usd = 50.0;
    cfg.cross_stablecoin_max_depeg_bps = 30.0;
    cfg.market_meta.max_oracle_divergence_bps = 25.0;
    cfg.market_meta.multi_oracle = Some(MultiOraclePolicy {
        min_sources: 2,
        max_oracle_age_ms: 5_000,
        max_future_skew_ms: 2_000,
        max_inter_source_spread_bps: 15.0,
    });
    cfg.validate().unwrap();

    let p = SimVenuePort::new(cfg.primary.clone(), 200.0).unwrap();
    let h = SimVenuePort::new(cfg.hedge.clone(), 200.0).unwrap();
    let mut coord =
        PairBasisCoordinator::new(cfg.clone(), p.clone(), h.clone(), 400.0, 20_000, None).unwrap();
    let t0 = 1_700_000_000_000_u64;

    // 1. Unit invariant: untrusted FX omits primary oracle instead of scaling it by 1:1.
    let raw_p = ReferenceOracleSample {
        source_id: "arcus".into(),
        price: dec("100.25"),
        source_ms: t0 - 100,
        receipt_ms: t0 - 100,
    };
    let raw_h = ReferenceOracleSample {
        source_id: "hyperliquid:xyz".into(),
        price: dec("100.00"),
        source_ms: t0 - 100,
        receipt_ms: t0 - 100,
    };
    let untrusted = resolve_pair_oracle_inputs(
        Some(raw_p.clone()),
        Some(raw_h.clone()),
        Decimal::ONE,
        true,
        &mk_book(t0, "99.99", "100.01"),
        &mk_book(t0, "100.24", "100.26"),
        t0,
        cfg.max_venue_clock_skew_ms,
        &cfg.market_meta,
    );
    assert_eq!(untrusted.reference_oracles.len(), 1);
    assert_eq!(
        untrusted.reference_oracles[0].source_id,
        "hedge:hyperliquid:xyz"
    );

    // 2. Missing FX with active multi_oracle MUST preserve FX block + fx_blocks without tripping
    //    multi_oracle_consensus_failed or incrementing oracle_blocked_entries.
    p.set_book(mk_book(t0, "99.99", "100.01"));
    h.set_book(mk_book(t0, "100.24", "100.26"));
    p.set_oracle_sample(Some(raw_p));
    h.set_oracle_sample(Some(raw_h));
    let no_fx = coord.step(t0, None, SessionRegime::UsRth).await.unwrap();
    assert!(
        matches!(no_fx, PairStepOutcome::Hold { ref reason } if reason.contains("fx")),
        "expected FX hold reason when FX is missing, got {no_fx:?}"
    );
    assert_eq!(coord.metrics().fx_blocks, 1);
    assert_eq!(coord.core().counters.oracle_blocked_entries, 0);

    // 3. Depegged FX (-100 bp > 30 bp) MUST also increment fx_blocks and NOT oracle_blocked_entries.
    let t1 = t0 + 100;
    p.set_book(mk_book(t1, "99.99", "100.01"));
    h.set_book(mk_book(t1, "100.24", "100.26"));
    let depeg = coord
        .step(
            t1,
            Some(FxQuote::new(0.9900, 1.0, t1)),
            SessionRegime::UsRth,
        )
        .await
        .unwrap();
    assert!(
        matches!(depeg, PairStepOutcome::Hold { ref reason } if reason.contains("depeg")),
        "expected FX depeg reason, got {depeg:?}"
    );
    assert_eq!(coord.metrics().fx_blocks, 2);
    assert_eq!(coord.core().counters.oracle_blocked_entries, 0);

    // 4. With valid FX + valid multi-oracle consensus (~100.00), diverged hedge_mid (100.50, +50bp)
    //    MUST still be caught by multi_oracle dual-leg check and increment oracle_blocked_entries.
    let t2 = t1 + 100;
    p.set_book(mk_book(t2, "100.24", "100.26")); // * 0.9975 = ~100.00 USDC
    h.set_book(mk_book(t2, "100.49", "100.51")); // +50 bp above 100.00 consensus
    let div_multi = coord
        .step(
            t2,
            Some(FxQuote::new(0.9975, 1.0, t2)),
            SessionRegime::UsRth,
        )
        .await
        .unwrap();
    assert!(
        matches!(div_multi, PairStepOutcome::Hold { ref reason } if reason == "oracle_divergence_reduce_only"),
        "expected multi_oracle hedge divergence block, got {div_multi:?}"
    );
    assert_eq!(coord.core().counters.oracle_blocked_entries, 1);
}

#[test]
fn market_meta_config_validation_rejects_invalid_knobs() {
    let mut c = PairMarketMetaConfig::default();
    assert!(c.validate().is_ok());

    c.require_fresh_funding_for_entry = true;
    assert!(c.validate().is_err());

    c.funding_settlement.enabled = true;
    assert!(c.validate().is_ok());

    c.max_oracle_divergence_bps = 0.0;
    assert!(c.validate().is_err());

    c.max_oracle_divergence_bps = 25.0;
    c.funding_settlement_sync_tol_ms = 60_001;
    assert!(c.validate().is_err());
}

#[tokio::test]
async fn pre_dispatch_guard_revalidates_funding_blackout_expiry_and_oracle_drift_across_awaits() {
    use aleph_domain::{Clock, MonotonicNs};
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };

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

    let make_coord = |multi: bool| {
        let mut cfg: PairBasisConfig = test_support::test_cfg(
            "hl_xyz_guard_reval",
            mk_spec(VenueKind::TradeXyz, "xyz:NVDA", "USDC"),
            mk_spec(VenueKind::Entropy, "io:NVDA", "USDC"),
        );
        cfg.max_order_usd = 50.0;
        cfg.max_book_age_ms = 10_000;
        cfg.market_meta.funding_settlement = FundingSettlementConfig {
            enabled: true,
            pre_settlement_blackout_ms: 120_000,
            adverse_funding_block_bps: 0.5,
            funding_exit_weight: 0.5,
            max_exit_bp_adjust: 5.0,
            ..Default::default()
        };
        cfg.market_meta.require_fresh_funding_for_entry = true;
        cfg.market_meta.max_funding_sample_age_ms = 120_000;
        cfg.market_meta.max_oracle_divergence_bps = 25.0;
        cfg.market_meta.max_oracle_sample_age_ms = 5_000;
        if multi {
            cfg.market_meta.multi_oracle = Some(MultiOraclePolicy {
                min_sources: 2,
                max_oracle_age_ms: 5_000,
                max_future_skew_ms: 2_000,
                max_inter_source_spread_bps: 15.0,
            });
        }
        cfg.validate().unwrap();
        let p = SimVenuePort::new(cfg.primary.clone(), 200.0).unwrap();
        let h = SimVenuePort::new(cfg.hedge.clone(), 200.0).unwrap();
        let coord =
            PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 400.0, 20_000, None).unwrap();
        (coord, p, h)
    };

    let mk_fund = |rate: f64, settle: u64, sampled: u64| VenueLegFundingSample {
        rate_bps_per_period: rate,
        period_ms: 3_600_000,
        next_settlement_ms: settle,
        sampled_at_ms: sampled,
    };
    let mk_ora = |id: &str, px: &str, ts: u64| ReferenceOracleSample {
        source_id: id.into(),
        price: dec(px),
        source_ms: ts,
        receipt_ms: ts,
    };

    // Wednesday 2026-12-16 16:00:00 UTC (mid-US RTH so +200ms stays in the exact same regime).
    let t0 = 1_797_436_800_000_u64;

    // 1. Pre-send clock advance (+200ms) crosses into pre_settlement_blackout_ms (120_000ms)
    //    with adverse funding carry (-2.0 bps < -0.5) -> Guard::check blocks BEFORE wire send!
    {
        let (mut coord, p, h) = make_coord(false);
        p.set_book(mk_book(t0, "99.98", "100.00"));
        h.set_book(mk_book(t0, "100.20", "100.22"));
        p.set_funding_sample(Some(mk_fund(3.0, t0 + 120_100, t0 - 1_000)));
        h.set_funding_sample(Some(mk_fund(1.0, t0 + 120_100, t0 - 1_000)));
        let clk_val = Arc::new(AtomicU64::new(t0));
        let clk = StepClock(Arc::clone(&clk_val));
        let bumped = Arc::clone(&clk_val);
        let out = coord
            .step_live(
                &clk,
                |_, _, _| None,
                move |_| {
                    bumped.store(t0 + 200, Ordering::SeqCst);
                    None
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(out, PairStepOutcome::Hold { ref reason } if reason == "funding_blackout_adverse_carry"),
            "pre-dispatch blackout crossing must block entry: {out:?}"
        );
        assert_eq!(coord.metrics().executed_entries, 0);
        assert!(coord.core().inv_primary().is_zero());
    }

    // 2. Pre-send clock advance (+200ms) ages multi-oracle samples past max_oracle_age_ms (5_000ms)
    //    -> Guard::check blocks with multi_oracle_consensus_failed!
    {
        let (mut coord, p, h) = make_coord(true);
        p.set_book(mk_book(t0, "99.98", "100.00"));
        h.set_book(mk_book(t0, "100.20", "100.22"));
        p.set_funding_sample(Some(mk_fund(1.0, t0 + 600_000, t0 - 1_000)));
        h.set_funding_sample(Some(mk_fund(3.0, t0 + 600_000, t0 - 1_000)));
        p.set_oracle_sample(Some(mk_ora("hl_xyz", "100.10", t0 - 4_900)));
        h.set_oracle_sample(Some(mk_ora("hl_io", "100.10", t0 - 4_900)));
        let clk_val = Arc::new(AtomicU64::new(t0));
        let clk = StepClock(Arc::clone(&clk_val));
        let bumped = Arc::clone(&clk_val);
        let out = coord
            .step_live(
                &clk,
                |_, _, _| None,
                move |_| {
                    bumped.store(t0 + 200, Ordering::SeqCst);
                    None
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(out, PairStepOutcome::Hold { ref reason } if reason == "multi_oracle_consensus_failed"),
            "pre-dispatch stale multi-oracle must block entry: {out:?}"
        );
        assert_eq!(coord.metrics().executed_entries, 0);
    }

    // 3. Background meta poller publishes a +60bp divergent oracle right before dispatch ->
    //    Guard::check blocks with oracle_divergence_reduce_only!
    {
        let (mut coord, p, h) = make_coord(false);
        p.set_book(mk_book(t0, "99.98", "100.00"));
        h.set_book(mk_book(t0, "100.20", "100.22"));
        p.set_funding_sample(Some(mk_fund(1.0, t0 + 600_000, t0 - 1_000)));
        h.set_funding_sample(Some(mk_fund(3.0, t0 + 600_000, t0 - 1_000)));
        h.set_oracle_sample(Some(mk_ora("hl_io", "100.10", t0 - 100)));
        let clk_val = Arc::new(AtomicU64::new(t0));
        let clk = StepClock(Arc::clone(&clk_val));
        let h_mut = h.clone();
        let bumped = Arc::clone(&clk_val);
        let out = coord
            .step_live(
                &clk,
                |_, _, _| None,
                move |_| {
                    bumped.store(t0 + 50, Ordering::SeqCst);
                    h_mut.set_oracle_sample(Some(mk_ora("hl_io", "100.80", t0 + 50)));
                    None
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(out, PairStepOutcome::Hold { ref reason } if reason == "oracle_divergence_reduce_only"),
            "fresh divergent oracle arriving pre-dispatch must block entry: {out:?}"
        );
        assert_eq!(coord.metrics().executed_entries, 0);
    }

    // 4. Direct unit checks: single-oracle expiry (oracle_stale_at_dispatch) & funding expiry.
    let mut meta_cfg = PairMarketMetaConfig::default();
    meta_cfg.funding_settlement.enabled = true;
    meta_cfg.max_funding_sample_age_ms = 60_000;
    meta_cfg.max_oracle_sample_age_ms = 5_000;
    let (pb, hb) = (
        mk_book(t0, "99.98", "100.00"),
        mk_book(t0, "100.20", "100.22"),
    );
    assert_eq!(
        revalidate_entry_market_meta(
            &meta_cfg,
            2_000,
            t0 + 200,
            &pb,
            &hb,
            EntryMarketMetaDecision {
                direction_primary_buy: true,
                primary_price_scale: Decimal::ONE,
                had_funding_at_decision: true,
                had_oracle_at_decision: false,
            },
            Some(mk_fund(1.0, t0 + 600_000, t0 - 59_900)),
            Some(mk_fund(2.0, t0 + 600_000, t0 - 59_900)),
            None,
            None,
        ),
        Some("funding_sample_missing_or_stale")
    );
    assert_eq!(
        revalidate_entry_market_meta(
            &meta_cfg,
            2_000,
            t0 + 200,
            &pb,
            &hb,
            EntryMarketMetaDecision {
                direction_primary_buy: true,
                primary_price_scale: Decimal::ONE,
                had_funding_at_decision: false,
                had_oracle_at_decision: true,
            },
            None,
            None,
            None,
            Some(mk_ora("hl_io", "100.10", t0 - 4_900)),
        ),
        Some("oracle_stale_at_dispatch")
    );
}
