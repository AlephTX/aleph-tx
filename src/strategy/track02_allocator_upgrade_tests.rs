use super::*;

#[test]
fn non_actionable_sibling_does_not_phantom_starve_live_candidate() {
    let alloc = EdgePerQuotaAllocator::new(EdgePerQuotaConfig {
        min_net_edge_bps: 1.0,
        off_hours_imr_multiplier: 1.0,
        max_single_symbol_quota_share: 1.0,
    });
    let cands = vec![
        PairOpportunity {
            symbol: "PHANTOM".into(),
            net_expected_edge_bps: 50.0,
            requested_notional_usd: 1_000.0,
            base_imr_fraction: 0.20,
            is_off_hours: false,
            actionable: false,
            expected_api_weight: 1.0,
            existing_symbol_margin_usd: 0.0,
        },
        PairOpportunity {
            symbol: "LIVE".into(),
            net_expected_edge_bps: 5.0,
            requested_notional_usd: 500.0,
            base_imr_fraction: 0.20,
            is_off_hours: false,
            actionable: true,
            expected_api_weight: 1.0,
            existing_symbol_margin_usd: 0.0,
        },
    ];
    let res = alloc.allocate(&cands, 100.0);
    assert_eq!(res.len(), 1);
    assert_eq!(res[0].symbol, "LIVE");
    assert!((res[0].allocated_notional_usd - 500.0).abs() < 1e-6);
}

#[test]
fn total_budget_cap_and_existing_symbol_margin_prevent_concentration_and_denominator_shrink() {
    let alloc = EdgePerQuotaAllocator::new(EdgePerQuotaConfig {
        min_net_edge_bps: 1.0,
        off_hours_imr_multiplier: 1.0,
        max_single_symbol_quota_share: 0.50,
    });
    // Total portfolio margin budget = 100; max single-symbol share = 50.
    // SYM_A already holds 40 margin; SYM_B holds 0. Available margin = 60.
    let cands = vec![
        PairOpportunity {
            symbol: "SYM_A".into(),
            net_expected_edge_bps: 12.0,
            requested_notional_usd: 200.0, // wants 40 margin, but cap leaves 50 - 40 = 10
            base_imr_fraction: 0.20,
            is_off_hours: false,
            actionable: true,
            expected_api_weight: 1.0,
            existing_symbol_margin_usd: 40.0,
        },
        PairOpportunity {
            symbol: "SYM_B".into(),
            net_expected_edge_bps: 8.0,
            requested_notional_usd: 250.0, // wants 50 margin, allowed against 100 total cap
            base_imr_fraction: 0.20,
            is_off_hours: false,
            actionable: true,
            expected_api_weight: 1.0,
            existing_symbol_margin_usd: 0.0,
        },
    ];
    let res = alloc.allocate_with_context(
        &cands,
        60.0,
        QuotaAllocationContext {
            total_margin_budget_usd: Some(100.0),
            api_weight_shadow_price_usd: 0.0,
        },
    );
    assert_eq!(res.len(), 2);
    assert_eq!(res[0].symbol, "SYM_A");
    assert!((res[0].margin_required_usd - 10.0).abs() < 1e-6);
    assert_eq!(res[1].symbol, "SYM_B");
    assert!((res[1].margin_required_usd - 50.0).abs() < 1e-6);
}

#[test]
fn api_weight_shadow_price_penalizes_heavy_clips_and_zero_matches_legacy() {
    let alloc = EdgePerQuotaAllocator::new(EdgePerQuotaConfig {
        min_net_edge_bps: 1.0,
        off_hours_imr_multiplier: 1.0,
        max_single_symbol_quota_share: 1.0,
    });
    let cands = vec![
        PairOpportunity {
            symbol: "HEAVY".into(),
            net_expected_edge_bps: 6.0,
            requested_notional_usd: 100.0,
            base_imr_fraction: 0.20,
            is_off_hours: false,
            actionable: true,
            expected_api_weight: 4.0,
            existing_symbol_margin_usd: 0.0,
        },
        PairOpportunity {
            symbol: "LIGHT".into(),
            net_expected_edge_bps: 5.5,
            requested_notional_usd: 100.0,
            base_imr_fraction: 0.20,
            is_off_hours: false,
            actionable: true,
            expected_api_weight: 1.0,
            existing_symbol_margin_usd: 0.0,
        },
    ];
    let legacy = alloc.allocate(&cands, 20.0);
    assert_eq!(legacy[0].symbol, "HEAVY");

    let shadow = alloc.allocate_with_context(
        &cands,
        20.0,
        QuotaAllocationContext {
            total_margin_budget_usd: None,
            api_weight_shadow_price_usd: 5.0,
        },
    );
    // HEAVY eff_cost = 0.20 + 20/100 = 0.40 -> 15.0; LIGHT eff_cost = 0.20 + 5/100 = 0.25 -> 22.0.
    assert_eq!(shadow.len(), 1);
    assert_eq!(shadow[0].symbol, "LIGHT");
}
