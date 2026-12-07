use super::*;

fn d(s: &str) -> Decimal {
    s.parse().expect("valid decimal")
}

fn base_v2_cfg(is_rwa: bool) -> MultiDayCarryV2Config {
    MultiDayCarryV2Config {
        market: "NVDA".into(),
        legs: ["trade_xyz".into(), "lighter".into()],
        decision_start_ms: 1_795_000_000_000, // placeholder; overridden per test
        end_ms: 1_795_036_000_000,
        min_publication_lag_ms: 60_000,
        funding_intervals_ms: [3_600_000, 28_800_000], // 1h vs 8h async!
        funding_offsets_ms: [0, 0],
        settle_no_entry_window_ms: 0,
        capital_usd: d("1000"),
        leg_capital_usd: Some([d("500"), d("500")]),
        leg_mmr: [d("0.05"), d("0.05")],
        max_single_leg_leverage: d("3"),
        max_loss_budget_usd: d("400"),
        target_leg_notional_usd: d("500"),
        min_forecast_bps: d("5"),
        trailing_exit_threshold_bps: d("-50"),
        partner_fee_bps: d("1"),
        conditional_markout_bps: d("0.5"),
        min_entry_profit_bps: d("0.5"),
        max_basis_drawdown_bps: d("200"),
        leg_entry_fee_bps: [d("0.30"), d("0.00")],
        leg_exit_fee_bps: [d("0.30"), d("0.00")],
        stressed_exit_spread_bps: d("4"),
        fixed_overhead_usd_per_day: d("1.67"),
        exit_on_missing_witness: true,
        persistence_min_consecutive_slots: 3,
        persistence_edge_cost_mult: d("2.5"),
        max_prior_vol_bps: None,
        target_prior_rate_vol_bps: None,
        is_rwa,
        rwa_flatten_lead_ms: DEFAULT_RWA_FLATTEN_LEAD_MS,
    }
}

#[test]
fn rejects_zero_publication_lag() {
    let mut cfg = base_v2_cfg(false);
    cfg.min_publication_lag_ms = 0;
    assert!(cfg.validate().is_err());
}

#[test]
fn synchronized_dual_leg_deleveraging_restores_buffer_on_single_leg_drawdown() {
    let mut cfg = base_v2_cfg(false);
    let start = 1_794_888_000_000_u64; // aligned to 8h & 1h UTC (`1794888000000 % 28800000 == 0`)
    cfg.decision_start_ms = start;
    cfg.end_ms = start + UNIT_MS;
    cfg.target_leg_notional_usd = d("1500"); // 3x per leg on $500 isolated cap
    cfg.max_loss_budget_usd = d("800");
    cfg.max_basis_drawdown_bps = d("500");
    cfg.exit_on_missing_witness = false;
    let priors = vec![
        PriorSettlement {
            settled_at_ms: start - 3 * 3_600_000,
            rate_diff: d("0.0005"),
        },
        PriorSettlement {
            settled_at_ms: start - 2 * 3_600_000,
            rate_diff: d("0.0005"),
        },
        PriorSettlement {
            settled_at_ms: start - 3_600_000,
            rate_diff: d("0.0005"),
        },
    ];
    // Frozen sign = -1 (short leg0, long leg1). Move BOTH legs up 30%: net price PnL = 0,
    // BUT leg0 loses -$450 out of $500 isolated capital (`E0 = $50 < MM0 = $97.5`!), triggering L2!
    let frames = vec![
        CarryV2Frame {
            at_ms: start,
            leg0_price: d("100"),
            leg1_price: d("100"),
            witnessed_leg_rates: [None, None],
            observed_entry_quote_distance_bps: d("3"),
            leg_fx_to_usd: None,
        },
        CarryV2Frame {
            at_ms: start + 14_400_000,
            leg0_price: d("129"),
            leg1_price: d("129"),
            witnessed_leg_rates: [Some(d("0.0005")), None],
            observed_entry_quote_distance_bps: d("3"),
            leg_fx_to_usd: None,
        },
        CarryV2Frame {
            at_ms: cfg.end_ms,
            leg0_price: d("129"),
            leg1_price: d("129"),
            witnessed_leg_rates: [None, None],
            observed_entry_quote_distance_bps: d("3"),
            leg_fx_to_usd: None,
        },
    ];
    let rep = MultiDayCarryV2Scenario {
        config: cfg,
        prior_settlements: priors,
        frames,
    }
    .evaluate()
    .unwrap();
    assert!(rep.entered);
    assert!(
        rep.deleveraging_events >= 1
            || rep.exit_reason == CarryV2ExitReason::MarginDeleveragedToFlat
    );
    assert!(rep.cash_identity_reconciled);
    assert_eq!(rep.expected_leg_slots[1], 1); // only 1 8h slot in (start, end_ms]
}

#[test]
fn partial_deleveraging_keeps_remaining_fraction_when_recoverable() {
    let mut cfg = base_v2_cfg(false);
    let start = 1_794_888_000_000_u64;
    cfg.decision_start_ms = start;
    cfg.end_ms = start + UNIT_MS;
    cfg.funding_intervals_ms = [3_600_000, 3_600_000];
    cfg.target_leg_notional_usd = d("1500"); // 3x on $500 leg cap -> $1500 notional, MM = $75 (5%)
    cfg.max_loss_budget_usd = d("800");
    cfg.max_basis_drawdown_bps = d("500");
    cfg.exit_on_missing_witness = false;
    let priors = vec![
        PriorSettlement {
            settled_at_ms: start - 3 * 3_600_000,
            rate_diff: d("0.0005"),
        },
        PriorSettlement {
            settled_at_ms: start - 2 * 3_600_000,
            rate_diff: d("0.0005"),
        },
        PriorSettlement {
            settled_at_ms: start - 3_600_000,
            rate_diff: d("0.0005"),
        },
    ];
    // +26.5% move on short leg0: loss = $397.5 -> E0 ~= $102.5, MM0 = $94.875 -> buf ~7.4% (<15%),
    // recoverable by deleveraging part of the position to restore >= 25% buffer!
    let mut frames = vec![CarryV2Frame {
        at_ms: start,
        leg0_price: d("100"),
        leg1_price: d("100"),
        witnessed_leg_rates: [None, None],
        observed_entry_quote_distance_bps: d("3"),
        leg_fx_to_usd: None,
    }];
    for h in 1..=10_u64 {
        let px = if h >= 2 { d("126.5") } else { d("100") };
        frames.push(CarryV2Frame {
            at_ms: start + h * 3_600_000,
            leg0_price: px,
            leg1_price: px,
            witnessed_leg_rates: [Some(d("0.0005")), Some(d("0.0000"))],
            observed_entry_quote_distance_bps: d("3"),
            leg_fx_to_usd: None,
        });
    }
    let rep = MultiDayCarryV2Scenario {
        config: cfg,
        prior_settlements: priors,
        frames,
    }
    .evaluate()
    .unwrap();
    assert!(rep.entered);
    assert_eq!(rep.deleveraging_events, 1);
    assert_eq!(rep.exit_reason, CarryV2ExitReason::CampaignEnd);
    assert!(rep.exit_spread_cost_usd > Decimal::ZERO);
    assert!(rep.cash_identity_reconciled);
}

#[test]
fn rwa_half_day_black_friday_forces_11_et_flatten() {
    use crate::strategy::rwa_calendar::et_date_minute_to_utc_ms;
    use chrono::NaiveDate;
    // Black Friday 2026-11-27 closes at 13:00 ET -> flatten at 11:00 ET.
    let start =
        et_date_minute_to_utc_ms(NaiveDate::from_ymd_opt(2026, 11, 27).unwrap(), 9 * 60 + 30)
            .unwrap();
    let end = start + UNIT_MS;
    let mut cfg = base_v2_cfg(true);
    cfg.decision_start_ms = start;
    cfg.end_ms = end;
    cfg.funding_intervals_ms = [3_600_000, 3_600_000];
    cfg.funding_offsets_ms = [0, 0];
    let priors = vec![
        PriorSettlement {
            settled_at_ms: start - 3 * 3_600_000,
            rate_diff: d("0.0005"),
        },
        PriorSettlement {
            settled_at_ms: start - 2 * 3_600_000,
            rate_diff: d("0.0005"),
        },
        PriorSettlement {
            settled_at_ms: start - 3_600_000,
            rate_diff: d("0.0005"),
        },
    ];
    // Black Friday opens 09:30 ET (14:30 UTC), half-hour slots at :30 ET = UTC :30 -> use hourly UTC timestamps
    let t_1059 =
        et_date_minute_to_utc_ms(NaiveDate::from_ymd_opt(2026, 11, 27).unwrap(), 10 * 60 + 59)
            .unwrap();
    let t_1100 =
        et_date_minute_to_utc_ms(NaiveDate::from_ymd_opt(2026, 11, 27).unwrap(), 11 * 60).unwrap();
    let frames = vec![
        CarryV2Frame {
            at_ms: start,
            leg0_price: d("100"),
            leg1_price: d("100"),
            witnessed_leg_rates: [None, None],
            observed_entry_quote_distance_bps: d("3"),
            leg_fx_to_usd: None,
        },
        CarryV2Frame {
            at_ms: t_1059,
            leg0_price: d("100"),
            leg1_price: d("100"),
            witnessed_leg_rates: [None, None],
            observed_entry_quote_distance_bps: d("3"),
            leg_fx_to_usd: None,
        },
        CarryV2Frame {
            at_ms: t_1100,
            leg0_price: d("100"),
            leg1_price: d("100"),
            witnessed_leg_rates: [None, None],
            observed_entry_quote_distance_bps: d("3"),
            leg_fx_to_usd: None,
        },
        CarryV2Frame {
            at_ms: end,
            leg0_price: d("100"),
            leg1_price: d("100"),
            witnessed_leg_rates: [None, None],
            observed_entry_quote_distance_bps: d("3"),
            leg_fx_to_usd: None,
        },
    ];
    cfg.exit_on_missing_witness = false;
    let rep = MultiDayCarryV2Scenario {
        config: cfg,
        prior_settlements: priors,
        frames,
    }
    .evaluate()
    .unwrap();
    assert!(rep.entered);
    assert_eq!(rep.exit_reason, CarryV2ExitReason::RwaPreCloseFlatten);
    assert!(rep.cash_identity_reconciled);
}
