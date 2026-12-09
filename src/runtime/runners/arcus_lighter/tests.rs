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

#[test]
fn shm_validation_enforces_arcus_exchange_id_7_and_lighter_2() {
    let mut cfg = arcus_cfg();
    cfg.shm_book_feed.enabled = true;
    cfg.shm_book_feed.symbol_id = 1006;
    cfg.shm_book_feed.entropy_exchange_id = 9; // wrong default (entropy instead of arcus)
    cfg.shm_book_feed.lighter_exchange_id = 2;
    assert!(cfg.validate().is_err());

    cfg.shm_book_feed.entropy_exchange_id = 7;
    cfg.shm_book_feed.lighter_exchange_id = 8; // wrong lighter exchange
    assert!(cfg.validate().is_err());

    cfg.shm_book_feed.lighter_exchange_id = 2;
    assert!(cfg.validate().is_ok());
}

#[test]
fn portfolio_cap_block_releases_engine_to_idle_and_zeroes_reservation() {
    use crate::daily_loss::{DailyLossGuard, utc_day_now};
    use crate::order_budget::SharedPortfolioGrossLedger;
    use crate::runtime::runners::entropy_lighter::portfolio_slot::{
        check_and_reserve_portfolio_entry, sync_portfolio_ledger,
    };
    use crate::strategy::basis_core::BasisMarketContext;
    use crate::strategy::sequential_basis::{
        SequentialAction, SequentialBasisEngine, SequentialBooksInput, SequentialLegTerminalInput,
    };

    let tmp_ledger = std::env::temp_dir().join(format!(
        "aleph_arc_port_{}_{}.json",
        std::process::id(),
        aleph_domain::Clock::now_unix_ns(&aleph_domain::SystemClock)
    ));
    let mut cfg = arcus_cfg();
    cfg.portfolio_cap.ledger_path = Some(tmp_ledger.clone());
    cfg.portfolio_cap.max_gross_notional_usd = Some(100.0);

    let ledger = SharedPortfolioGrossLedger::open(&tmp_ledger).unwrap();
    // Another running slot already holds $85 -> adding $40 dual-leg notional exceeds $100 cap.
    ledger
        .sync_slot_gross("other:slot", 85.0, 0.0, 1_700_000_000_000)
        .unwrap();
    let portfolio = (ledger, "MU-USD:164".to_owned(), 100.0);

    let mut engine =
        SequentialBasisEngine::new(cfg.clone(), SequentialLegConstraints::default(), 88, 1)
            .unwrap();
    let dl = DailyLossGuard::open(None, cfg.daily_loss_limit_pct, 100.0, utc_day_now()).unwrap();
    let arc_b = NormalizedLegBook {
        source_ms: 1_700_000_000_000,
        receipt_ms: 1_700_000_000_005,
        bid_px: dec("99.95"),
        bid_sz: dec("5.0"),
        ask_px: dec("100.00"),
        ask_sz: dec("5.0"),
        bids: vec![(dec("99.95"), dec("5.0"))],
        asks: vec![(dec("100.00"), dec("5.0"))],
    };
    let lt_b = NormalizedLegBook {
        source_ms: 1_700_000_000_000,
        receipt_ms: 1_700_000_000_005,
        bid_px: dec("100.12"),
        bid_sz: dec("5.0"),
        ask_px: dec("100.14"),
        ask_sz: dec("5.0"),
        bids: vec![(dec("100.12"), dec("5.0"))],
        asks: vec![(dec("100.14"), dec("5.0"))],
    };
    let act = engine.on_books_with_context(
        SequentialBooksInput {
            now_ms: 1_700_000_000_010,
            mono_ns: 10_000_000,
            entropy_book: &arc_b,
            lighter_book: &lt_b,
            daily_loss: &dl,
            reference_oracle_px: None,
        },
        BasisMarketContext::default(),
    );
    let SequentialAction::DispatchLeg1 {
        client_id,
        qty,
        limit_price,
        ..
    } = act
    else {
        panic!("expected DispatchLeg1");
    };
    let blocked = check_and_reserve_portfolio_entry(
        &portfolio,
        &engine,
        qty,
        limit_price,
        dec("100.0"),
        1_700_000_000_010,
    )
    .unwrap();
    assert_eq!(blocked, Some("portfolio_cap_blocked"));
    assert_eq!(engine.oms().active_order_count(), 1);

    let follow = engine
        .on_leg1_terminal(SequentialLegTerminalInput {
            now_ms: 1_700_000_000_010,
            mono_ns: 10_000_000,
            client_id: &client_id,
            venue_order_id: None,
            filled_qty: Decimal::ZERO,
            avg_fill_px: Decimal::ZERO,
            fee_usd: 0.0,
            status_label: "portfolio_cap_blocked",
            entropy_book: &arc_b,
            lighter_book: &lt_b,
            daily_loss: &dl,
        })
        .unwrap();
    assert!(matches!(follow, SequentialAction::Hold { .. }));
    assert_eq!(engine.oms().active_order_count(), 0);
    assert_eq!(engine.oms().total_reserved_qty(None, None), Decimal::ZERO);
    sync_portfolio_ledger(Some(&portfolio), &engine, 100.0, 1_700_000_000_020);
    let _ = std::fs::remove_file(&tmp_ledger);
}

#[test]
fn periodic_refresh_ms_timestamps_do_not_lock_dual_refresh_on_us_watermark() {
    use crate::daily_loss::{DailyLossGuard, utc_day_now};
    use crate::runtime::runners::entropy_lighter::reconcile_watermark::{
        RefreshDecision, VenuePositionWatermarkGuard,
    };
    use crate::strategy::basis_core::BasisMarketContext;
    use crate::strategy::sequential_basis::{
        SequentialAction, SequentialBasisEngine, SequentialBooksInput,
    };

    let mut cfg = arcus_cfg();
    cfg.post_trade_refresh_lock = true;
    let mut engine =
        SequentialBasisEngine::new(cfg.clone(), SequentialLegConstraints::default(), 88, 1)
            .unwrap();
    let dl = DailyLossGuard::open(None, cfg.daily_loss_limit_pct, 100.0, utc_day_now()).unwrap();
    let mut wg = VenuePositionWatermarkGuard::seeded(1_700_000_000_000, 1_700_000_000_000_000);
    let lt_tx_us = Some(1_700_000_000_123_456_u64);
    let now_ms = 1_700_000_001_000_u64;
    assert!(matches!(
        wg.accept_refresh_with_positions(now_ms, Some(Decimal::ZERO), lt_tx_us, false),
        RefreshDecision::Accept { .. }
    ));
    // Reconcile uses millisecond `now_ms`, never microsecond `lt_tx_us`.
    engine.reconcile_positions(Decimal::ZERO, Decimal::ZERO, now_ms, now_ms, now_ms);

    let arc_b = NormalizedLegBook {
        source_ms: now_ms + 50,
        receipt_ms: now_ms + 55,
        bid_px: dec("99.95"),
        bid_sz: dec("5.0"),
        ask_px: dec("100.00"),
        ask_sz: dec("5.0"),
        bids: vec![(dec("99.95"), dec("5.0"))],
        asks: vec![(dec("100.00"), dec("5.0"))],
    };
    let lt_b = NormalizedLegBook {
        source_ms: now_ms + 50,
        receipt_ms: now_ms + 55,
        bid_px: dec("100.12"),
        bid_sz: dec("5.0"),
        ask_px: dec("100.14"),
        ask_sz: dec("5.0"),
        bids: vec![(dec("100.12"), dec("5.0"))],
        asks: vec![(dec("100.14"), dec("5.0"))],
    };
    let act = engine.on_books_with_context(
        SequentialBooksInput {
            now_ms: now_ms + 60,
            mono_ns: 60_000_000,
            entropy_book: &arc_b,
            lighter_book: &lt_b,
            daily_loss: &dl,
            reference_oracle_px: None,
        },
        BasisMarketContext::default(),
    );
    assert!(
        matches!(act, SequentialAction::DispatchLeg1 { .. }),
        "dual_refresh_ok must remain unlocked after ms reconcile, got {act:?}"
    );
}

#[tokio::test]
async fn flatten_once_fails_closed_when_process_lock_held() {
    use crate::runtime::app_harness::ProcessLockGuard;
    let ns = aleph_domain::Clock::now_unix_ns(&aleph_domain::SystemClock);
    let tmp_dir = std::env::temp_dir().join(format!("aleph_arc_lock_{}_{ns}", std::process::id()));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let cfg_path = tmp_dir.join("cfg.toml");
    let env_path = tmp_dir.join("env");
    let journal_path = tmp_dir.join("j.ndjson");
    let dl_path = tmp_dir.join("dl.json");
    std::fs::write(
        &cfg_path,
        format!(
            "network = \"mainnet\"\nhl_dex = \"arcus\"\nhl_coin = \"MU-USD\"\nlighter_market_id = 164\nlighter_symbol = \"MU\"\nrequire_hl_growth_mode = false\nrequire_reference_oracle_for_entry = false\njournal_path = \"{}\"\ndaily_loss_state_path = \"{}\"\n",
            journal_path.display(),
            dl_path.display()
        ),
    )
    .unwrap();
    std::fs::write(&env_path, "").unwrap();
    let _guard = ProcessLockGuard::acquire(journal_path.with_extension("lock")).unwrap();
    let err = super::run_flatten_once(&cfg_path, &env_path, &aleph_domain::SystemClock)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("lock"), "unexpected err: {err}");
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn clean_shutdown_requires_zero_residual_and_errors() {
    use super::can_write_clean_shutdown;
    let clean = super::FlattenOutcome::default();
    assert!(can_write_clean_shutdown(
        Decimal::ZERO,
        Decimal::ZERO,
        0,
        Some(&clean)
    ));
    let non_flat = super::FlattenOutcome {
        residual_non_flat: true,
        ..clean
    };
    assert!(!can_write_clean_shutdown(
        dec("0.1"),
        Decimal::ZERO,
        0,
        Some(&non_flat)
    ));
}
