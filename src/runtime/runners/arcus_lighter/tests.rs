use super::preflight::{build_arcus_lighter_constraints, build_check_json, validate_canary_live};
use super::shadow::ArcusShadowRunner;
use super::venues::{arcus_bbo_to_normalized, parse_arcus_position};
use super::{Command, load_config, parse_command};
use crate::exchanges::arcus::{self, Market as ArcusMarket, Position as ArcusPosition};
use crate::runtime::runners::entropy_lighter;
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::sequential_basis::{EntropyLighterConfig, SequentialLegConstraints};
use crate::strategy::track02_allocator::Track02ExtensionsConfig;
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::str::FromStr;

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn arcus_cfg() -> EntropyLighterConfig {
    let mut cfg = EntropyLighterConfig {
        network: "mainnet".to_owned(),
        hl_dex: "arcus".to_owned(),
        hl_coin: "MU-USD".to_owned(),
        lighter_market_id: 164,
        lighter_symbol: "MU".to_owned(),
        entry_bp: 3.0,
        exit_bp: 0.0,
        persist_ms: 0,
        slippage_bps: 8.0,
        clip_usd: 20.0,
        max_notional_usd: 20.0,
        canary_max_order_usd: 20.0,
        canary_max_total_notional_usd: 20.0,
        allocated_capital_usd: 100.0,
        max_hold_ms: 28_800_000,
        entropy_maker_fee_bps: Some(0.0),
        entropy_entry_fee_bps: 1.12,
        entropy_exit_fee_bps: 1.12,
        lighter_entry_fee_bps: 0.0,
        lighter_exit_fee_bps: 0.0,
        require_hl_growth_mode: false,
        require_reference_oracle_for_entry: false,
        track02_extensions: Some(Track02ExtensionsConfig {
            leg1_passive_wait_ms: 2_500,
            leg1_passive_cancel_edge_floor_bps: Some(0.5),
            ..Track02ExtensionsConfig::default()
        }),
        ..EntropyLighterConfig::default()
    };
    cfg.lighter_budget.shared_quota_dir = Some("state/shared_lighter_quota".into());
    cfg.portfolio_cap.ledger_path = Some("state/shared_portfolio_gross.json".into());
    cfg.portfolio_cap.max_gross_notional_usd = Some(500.0);
    cfg
}

fn sample_arcus_market() -> ArcusMarket {
    serde_json::from_value(serde_json::json!({
        "marketId": 88,
        "marketDisplayName": "MU-USD",
        "status": "ONLINE",
        "type": "PERPETUAL",
        "baseAsset": "MU",
        "quoteAsset": "USD",
        "tickSize": "0.01",
        "stepSize": "0.01",
        "minOrderSize": "0.01",
        "maxOrderSize": "1000",
        "minOrderNotional": "10",
        "tickTiers": []
    }))
    .unwrap()
}

#[test]
fn arcus_lighter_config_isolated_from_entropy_lighter_runner() {
    let example = std::path::Path::new("config.arcus_lighter_basis.example.toml");
    let cfg = load_config(example).expect("arcus example config must parse");
    assert_eq!(cfg.hl_dex, "arcus");
    assert_eq!(cfg.to_basis_core_config().primary_venue_id, "arcus");
    assert!(
        entropy_lighter::load_config(example).is_err(),
        "entropy_lighter runner must reject hl_dex = 'arcus'"
    );
    let chk = build_check_json(&cfg).unwrap();
    assert_eq!(chk["status"], "Configuration OK");
    assert_eq!(chk["arcus_capability_tier"], "arcus:level_0");
    assert_eq!(chk["lighter_capability_tier"], "lighter:standard");
}

#[test]
fn cli_flags_enforce_confirm_live_canary() {
    let bad_live = ["--canary", "c.toml", "--env", ".env"].map(str::to_owned);
    assert!(parse_command(&bad_live).is_err());
    let ok_live = [
        "--canary",
        "c.toml",
        "--env",
        ".env",
        "--confirm-live-canary",
    ]
    .map(str::to_owned);
    assert!(matches!(
        parse_command(&ok_live).unwrap(),
        Command::CanaryLive { .. }
    ));

    let bad_flat = ["--flatten-once", "c.toml", "--env", ".env"].map(str::to_owned);
    assert!(parse_command(&bad_flat).is_err());
    let ok_flat = [
        "--flatten-once",
        "c.toml",
        "--env",
        ".env",
        "--confirm-live-canary",
    ]
    .map(str::to_owned);
    assert!(matches!(
        parse_command(&ok_flat).unwrap(),
        Command::FlattenOnce { .. }
    ));
}

#[test]
fn validate_live_rejects_oracle_requirement_for_arcus() {
    let mut cfg = arcus_cfg();
    cfg.dry_run = false;
    cfg.live_enabled = true;
    assert!(validate_canary_live(&cfg).is_ok());

    cfg.require_reference_oracle_for_entry = true;
    assert!(validate_canary_live(&cfg).is_err());
}

#[test]
fn arcus_constraints_and_position_parsing() {
    let mkt = sample_arcus_market();
    let c = build_arcus_lighter_constraints(&mkt, 3, 2).unwrap();
    assert_eq!(c.entropy_sz_decimals, 2);
    assert_eq!(c.lighter_size_decimals, 3);
    assert_eq!(c.lighter_price_decimals, 2);

    let mut positions = BTreeMap::new();
    positions.insert(
        88,
        ArcusPosition {
            market_id: 88,
            market_display_name: "MU-USD".to_owned(),
            side: "LONG".to_owned(),
            size: dec("0.25"),
        },
    );
    positions.insert(
        99,
        ArcusPosition {
            market_id: 99,
            market_display_name: "NVDA-USD".to_owned(),
            side: "SHORT".to_owned(),
            size: dec("-1.0"),
        },
    );
    assert_eq!(parse_arcus_position(&positions, 88), dec("0.25"));

    let book: arcus::Book = serde_json::from_value(serde_json::json!({
        "bestBid": {"price": "99.90", "size": "2.0"},
        "bestAsk": {"price": "100.00", "size": "3.0"},
        "lastSequenceId": 1,
        "globalSequenceId": 1,
        "timestamp": 1_700_000_000_000_000_u64
    }))
    .unwrap();
    let nb = arcus_bbo_to_normalized(&book, 1_700_000_000_010).unwrap();
    assert_eq!(nb.source_ms, 1_700_000_000_000);
    assert_eq!(nb.bid_px, dec("99.90"));
}

#[test]
fn shadow_runner_accepts_passive_leg1_config_and_executes_pair() {
    let cfg = arcus_cfg();
    let mut runner = ArcusShadowRunner::new(
        cfg.clone(),
        SequentialLegConstraints {
            entropy_sz_decimals: 2,
            entropy_min_order_notional_usd: 10.0,
            lighter_size_decimals: 2,
            lighter_price_decimals: 2,
            lighter_min_order_notional_usd: 10.0,
        },
        88,
        None,
    )
    .unwrap();

    let arc_book = NormalizedLegBook {
        source_ms: 1_700_000_000_000,
        receipt_ms: 1_700_000_000_005,
        bid_px: dec("99.95"),
        bid_sz: dec("5.0"),
        ask_px: dec("100.00"),
        ask_sz: dec("5.0"),
        bids: vec![(dec("99.95"), dec("5.0"))],
        asks: vec![(dec("100.00"), dec("5.0"))],
    };
    let lt_book = NormalizedLegBook {
        source_ms: 1_700_000_000_000,
        receipt_ms: 1_700_000_000_005,
        bid_px: dec("100.12"),
        bid_sz: dec("5.0"),
        ask_px: dec("100.14"),
        ask_sz: dec("5.0"),
        bids: vec![(dec("100.12"), dec("5.0"))],
        asks: vec![(dec("100.14"), dec("5.0"))],
    };
    let (act, _) = runner
        .step_books(&arc_book, &lt_book, 1_700_000_000_010, 10_000_000)
        .unwrap();
    assert!(
        matches!(
            act,
            crate::strategy::sequential_basis::SequentialAction::DispatchLeg1 { .. }
        ),
        "expected DispatchLeg1, got {act:?}"
    );
    assert_eq!(runner.sim_fills, 2);
}

#[test]
fn entropy_runner_rejects_arcus_toml_in_temp_file() {
    let tmp = std::env::temp_dir().join(format!(
        "aleph_arcus_test_{}_{}.toml",
        std::process::id(),
        aleph_domain::Clock::now_unix_ns(&aleph_domain::SystemClock)
    ));
    std::fs::write(
        &tmp,
        "network = \"mainnet\"\nhl_dex = \"arcus\"\nhl_coin = \"MU-USD\"\nlighter_market_id = 164\nlighter_symbol = \"MU\"\nrequire_hl_growth_mode = false\nrequire_reference_oracle_for_entry = false\n",
    )
    .unwrap();
    let res_arcus = load_config(&tmp);
    let res_entropy = entropy_lighter::load_config(&tmp);
    let _ = std::fs::remove_file(&tmp);
    assert!(res_arcus.is_ok());
    assert!(res_entropy.is_err());
}
