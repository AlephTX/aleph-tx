use super::*;
use crate::exchanges::hyperliquid::MarginSummary;

fn acct(val: &str, used: &str) -> HlAccountState {
    HlAccountState {
        margin_summary: MarginSummary {
            account_value: val.into(),
            total_ntl_pos: "0".into(),
            total_margin_used: used.into(),
        },
        asset_positions: Vec::new(),
        withdrawable: val.into(),
        time: 1_700_000_000_000,
    }
}

#[test]
fn manual_mode_isolates_hip3_dex_equity_without_double_counting_core() {
    let core = acct("18.00", "0.0");
    let xyz = acct("50.45", "5.0");
    let io = acct("21.92", "2.0");

    let (xyz_eq, xyz_used) =
        compute_hl_port_equity_and_margin("xyz", Some("disabled"), &core, &xyz, None).unwrap();
    let (io_eq, io_used) =
        compute_hl_port_equity_and_margin("io", Some("disabled"), &core, &io, None).unwrap();
    assert_eq!(xyz_eq, Decimal::new(5045, 2));
    assert_eq!(xyz_used, Decimal::new(50, 1));
    assert_eq!(io_eq, Decimal::new(2192, 2));
    assert_eq!(io_used, Decimal::new(20, 1));

    let spot = SpotClearinghouseState {
        balances: vec![crate::exchanges::hyperliquid::SpotBalance {
            coin: "USDC".into(),
            token: 0,
            total: "100.00".into(),
            hold: "0".into(),
        }],
    };
    let (uni_eq, _) =
        compute_hl_port_equity_and_margin("xyz", Some("unifiedAccount"), &core, &xyz, Some(&spot))
            .unwrap();
    assert_eq!(uni_eq, Decimal::new(10000, 2));
}

#[test]
fn shared_nonce_pool_reuses_same_monotonic_pool_per_signer_address() {
    let p1 = shared_hl_nonce_pool_for_signer("0xAbCd000000000000000000000000000000000001");
    let p2 = shared_hl_nonce_pool_for_signer("0xabcd000000000000000000000000000000000001");
    let n1 = p1.next_nonce_now(1_700_000_000_000).unwrap();
    let n2 = p2.next_nonce_now(1_700_000_000_000).unwrap();
    assert!(n2 > n1, "shared pool must strictly advance across ports");
}

#[tokio::test]
async fn account_cache_invalidation_evicts_target_dex_only() {
    let addr = "0xdeadbeef00000000000000000000000000000001";
    let cache = SHARED_HL_ACCOUNT_SNAP.get_or_init(|| AsyncMutex::new(BTreeMap::new()));
    {
        let mut g = cache.lock().await;
        g.insert(
            (addr.to_owned(), "xyz".to_owned()),
            (Instant::now(), acct("50.0", "0.0"), Vec::new()),
        );
        g.insert(
            (addr.to_owned(), "io".to_owned()),
            (Instant::now(), acct("22.0", "0.0"), Vec::new()),
        );
    }
    invalidate_hl_account_cache(addr, "xyz").await;
    let g = cache.lock().await;
    assert!(!g.contains_key(&(addr.to_owned(), "xyz".to_owned())));
    assert!(g.contains_key(&(addr.to_owned(), "io".to_owned())));
}

#[test]
fn growth_mode_validation_fails_closed_when_growth_mode_is_not_enabled() {
    assert!(validate_hl_live_growth_mode("growth_mode", "xyz:NVDA", Some("enabled")).is_ok());
    assert!(validate_hl_live_growth_mode("growth_mode", "xyz:NVDA", None).is_err());
    assert!(validate_hl_live_growth_mode("growth_mode", "xyz:NVDA", Some("disabled")).is_err());
    assert!(validate_hl_live_growth_mode("default", "BTC", None).is_ok());
}

#[test]
fn multi_dex_collateral_guard_rejects_unified_or_unknown_abstraction_and_allows_disabled() {
    let a = Some("0x1111111111111111111111111111111111111111");
    // TradeXYZ + Entropy on same account with unifiedAccount -> MUST reject!
    assert!(
        validate_hl_multi_dex_collateral(&[
            (VenueKind::TradeXyz, a, Some("unifiedAccount")),
            (VenueKind::Entropy, a, Some("unifiedAccount")),
        ])
        .is_err()
    );
    // portfolioMargin or unknown None -> MUST reject!
    assert!(
        validate_hl_multi_dex_collateral(&[
            (VenueKind::TradeXyz, a, Some("portfolioMargin")),
            (VenueKind::Entropy, a, Some("portfolioMargin")),
        ])
        .is_err()
    );
    assert!(
        validate_hl_multi_dex_collateral(&[
            (VenueKind::TradeXyz, a, None),
            (VenueKind::Entropy, a, None),
        ])
        .is_err()
    );
    // Isolated standard/disabled mode -> allowed!
    assert!(
        validate_hl_multi_dex_collateral(&[
            (VenueKind::TradeXyz, a, Some("disabled")),
            (VenueKind::Entropy, a, Some("disabled")),
        ])
        .is_ok()
    );
    // Single HL DEX (e.g. Arcus <-> TradeXYZ) with unifiedAccount -> single DEX, no double-count!
    assert!(
        validate_hl_multi_dex_collateral(&[
            (VenueKind::Arcus, None, None),
            (VenueKind::TradeXyz, a, Some("unifiedAccount")),
        ])
        .is_ok()
    );
}
