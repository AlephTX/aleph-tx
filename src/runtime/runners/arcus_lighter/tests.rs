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

fn leg_book(ts_ms: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    let (b, a, sz) = (dec(bid), dec(ask), dec("5.0"));
    NormalizedLegBook {
        source_ms: ts_ms,
        receipt_ms: ts_ms + 5,
        bid_px: b,
        bid_sz: sz,
        ask_px: a,
        ask_sz: sz,
        bids: vec![(b, sz)],
        asks: vec![(a, sz)],
    }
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
    static QUOTA_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let qseq = QUOTA_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    cfg.lighter_budget.shared_quota_dir = Some(std::env::temp_dir().join(format!(
        "alephtx_arcus_lighter_test_quota_{}_{qseq}",
        std::process::id()
    )));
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
fn validate_live_rejects_oracle_requirement_and_missing_shared_gates_for_arcus() {
    let mut cfg = arcus_cfg();
    cfg.dry_run = false;
    cfg.live_enabled = true;
    cfg.kill_switch_path = Some("state/kill_switch".into());
    assert!(validate_canary_live(&cfg).is_ok());

    let mut bad_oracle = cfg.clone();
    bad_oracle.require_reference_oracle_for_entry = true;
    assert!(validate_canary_live(&bad_oracle).is_err());

    let mut missing_ks = cfg.clone();
    missing_ks.kill_switch_path = None;
    assert!(validate_canary_live(&missing_ks).is_err());

    let mut disabled_fee_gate = cfg;
    disabled_fee_gate.enforce_roundtrip_fee_gate = false;
    assert!(validate_canary_live(&disabled_fee_gate).is_err());
}

#[test]
fn arcus_constraints_and_position_parsing() {
    let mkt = sample_arcus_market();
    for (size, price) in [(13, 2), (u8::MAX, 2), (3, 13)] {
        assert!(build_arcus_lighter_constraints(&mkt, size, price).is_err());
    }
    let mut invalid = sample_arcus_market();
    invalid.min_order_notional = dec("-1");
    assert!(build_arcus_lighter_constraints(&invalid, 3, 2).is_err());
    let c = build_arcus_lighter_constraints(&mkt, 3, 2).unwrap();
    assert_eq!(c.entropy_sz_decimals, 2);
    assert_eq!(c.lighter_size_decimals, 3);
    assert_eq!(c.lighter_price_decimals, 2);

    let mut mkt_scale7 = sample_arcus_market();
    mkt_scale7.step_size = dec("0.0000001");
    let c7 = build_arcus_lighter_constraints(&mkt_scale7, 3, 2).unwrap();
    assert_eq!(c7.entropy_sz_decimals, 7);
    assert_eq!(c7.entropy_step_size(), dec("0.0000001"));
    assert_eq!(c7.quantize_shared(dec("0.03049")).unwrap(), dec("0.03"));
    assert_eq!(
        c7.quantize_leg_qty(
            crate::strategy::sequential_basis::SequentialLeg::Entropy,
            dec("0.03049123"),
        )
        .unwrap(),
        dec("0.0304912")
    );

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
    let arc_b = leg_book(1_700_000_000_000, "99.95", "100.00");
    let lt_b = leg_book(1_700_000_000_000, "100.12", "100.14");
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

    let arc_b = leg_book(now_ms + 50, "99.95", "100.00");
    let lt_b = leg_book(now_ms + 50, "100.12", "100.14");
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

#[tokio::test]
async fn flatten_once_syncs_lighter_tracker_and_retries_partial_fill_cleanly() {
    use crate::exchanges::arcus::{Account as ArcusAccount, ArcusInfo, Network as ArcusNetwork};
    use crate::exchanges::lighter::trading::{LighterCredentials, LighterDomain, LighterTrading};
    use crate::order_tracker::{OrderSide, OrderTracker};
    use crate::runtime::runners::arcus_lighter::flatten_cli::{
        ArcusFlattenOps, run_flatten_with_ops,
    };
    use crate::runtime::runners::arcus_lighter::preflight::build_arcus_lighter_constraints;
    use crate::runtime::runners::arcus_lighter::venues::ArcusLighterHandles;
    use crate::runtime::runners::entropy_lighter::venues::L1IsolationCheck;
    use crate::runtime::runners::entropy_lighter::ws_state::EntropyLighterWsBundle;
    use serde_json::json;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let ob_hits = Arc::new(AtomicUsize::new(0));
    let send_hits = Arc::new(AtomicUsize::new(0));
    let nonce_seq = Arc::new(AtomicUsize::new(10));
    let state_phase = Arc::new(AtomicUsize::new(0)); // 0 => 0.20, 1 => 0.08, 2 => 0.00
    let ob_srv = Arc::clone(&ob_hits);
    let send_srv = Arc::clone(&send_hits);
    let nonce_srv = Arc::clone(&nonce_seq);
    let phase_srv = Arc::clone(&state_phase);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let lt_url = format!("http://{}", listener.local_addr().unwrap());
    let srv = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let mut reader = BufReader::new(stream);
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                continue;
            }
            let mut content_len = 0usize;
            loop {
                let mut hdr = String::new();
                reader.read_line(&mut hdr).await.unwrap();
                if hdr.trim().is_empty() {
                    break;
                }
                if let Some(val) = hdr.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_len = val.trim().parse().unwrap_or(0);
                }
            }
            if content_len > 0 {
                let mut body_buf = vec![0u8; content_len];
                reader.read_exact(&mut body_buf).await.unwrap();
            }
            let target = req_line.split_whitespace().nth(1).unwrap_or("/");
            let (ep, query) = target.split_once('?').unwrap_or((target, ""));
            let body = match ep {
                "/api/v1/orderBookOrders" => {
                    ob_srv.fetch_add(1, Ordering::AcqRel);
                    json!({
                        "code": 200,
                        "bids": [{"price": "100.00", "remaining_base_amount": "5.0"}],
                        "asks": [{"price": "100.10", "remaining_base_amount": "5.0"}]
                    })
                    .to_string()
                }
                "/api/v1/nextNonce" => {
                    let n = nonce_srv.fetch_add(1, Ordering::AcqRel);
                    json!({"code": 200, "nonce": n}).to_string()
                }
                "/api/v1/sendTx" => {
                    let attempt = send_srv.fetch_add(1, Ordering::AcqRel) + 1;
                    phase_srv.store(attempt, Ordering::Release);
                    json!({"code": 200, "tx_hash": format!("0xflat_{attempt}")}).to_string()
                }
                "/api/v1/accountActiveOrders" => json!({"code": 200, "orders": []}).to_string(),
                "/api/v1/accountOrders" => {
                    let coi: i64 = query
                        .split('&')
                        .find_map(|kv| kv.strip_prefix("client_order_indexes="))
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(1);
                    let ph = phase_srv.load(Ordering::Acquire);
                    let (status, filled, quote, ts) = if ph <= 1 {
                        ("canceled", "0.30", "30.00", 20_100_u64)
                    } else {
                        ("filled", "0.20", "20.00", 20_200_u64)
                    };
                    json!({
                        "code": 200,
                        "orders": [{
                            "client_order_index": coi,
                            "market_index": 0,
                            "owner_account_index": 1,
                            "status": status,
                            "filled_base_amount": filled,
                            "filled_quote_amount": quote,
                            "transaction_time": ts
                        }]
                    })
                    .to_string()
                }
                "/api/v1/account" => {
                    let ph = phase_srv.load(Ordering::Acquire);
                    let (pos, ts) = match ph {
                        0 => ("0.50", 20_000_u64),
                        1 => ("0.20", 20_100_u64),
                        _ => ("0.00", 20_200_u64),
                    };
                    json!({
                        "code": 200,
                        "accounts": [{
                            "index": 1,
                            "transaction_time": ts,
                            "positions": [{
                                "market_id": 0,
                                "symbol": "ETH",
                                "sign": 1,
                                "position": pos,
                                "avg_entry_price": "100.00",
                                "unrealized_pnl": "0",
                                "liquidation_price": "0"
                            }]
                        }]
                    })
                    .to_string()
                }
                other => panic!("unexpected Lighter mock endpoint {other}"),
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            reader.get_mut().write_all(resp.as_bytes()).await.unwrap();
            let _ = reader.get_mut().shutdown().await;
        }
    });

    let mut cfg = arcus_cfg();
    cfg.lighter_market_id = 0;
    cfg.lighter_symbol = "ETH".to_owned();
    cfg.ws_first_execution = false;
    cfg.shm_book_feed.enabled = false;
    let arc_market = sample_arcus_market();
    let constraints = build_arcus_lighter_constraints(&arc_market, 6, 2).unwrap();
    let priv_hex = "11".repeat(40);
    let creds = LighterCredentials::from_env(|k| match k {
        "LIGHTER_ACCOUNT_INDEX" => Some("1".to_owned()),
        "LIGHTER_PRIVATE_KEY" => Some(priv_hex.clone()),
        "LIGHTER_API_KEY_INDEX" => Some("4".to_owned()),
        "LIGHTER_CHAIN_ID" => Some("300".to_owned()),
        _ => None,
    })
    .unwrap();

    let tracker = Arc::new(OrderTracker::new());
    assert_eq!(tracker.confirmed_position(), 0.0);
    let mut lt_trading = LighterTrading::mock_multi_lane_test_client(&lt_url, 1, 7, None, None);
    lt_trading.test_auth_token = Some("fixture-read-auth");
    lt_trading.set_order_tracker(Arc::clone(&tracker));

    let handles = ArcusLighterHandles {
        cfg: cfg.clone(),
        arc_account: ArcusAccount::new("0x1111111111111111111111111111111111111111", 0).unwrap(),
        arc_info: ArcusInfo::new(ArcusNetwork::Testnet).unwrap(),
        arc_trading: None,
        arc_market,
        lighter_domain: LighterDomain::CoreTestnet,
        lighter_creds: creds,
        lighter_trading: None,
        lighter_tracker: Arc::clone(&tracker),
        http: reqwest::Client::builder().no_proxy().build().unwrap(),
        constraints,
        l1_isolation: L1IsolationCheck {
            isolated: true,
            warning: None,
        },
        arc_equity_usd: 100.0,
        lighter_equity_usd: 100.0,
        lighter_transaction_time: 20_000,
        arc_sequence_number: 1,
        shm_verified: false,
        flat_start_verified: false,
        arc_ws: None,
        lt_ws: EntropyLighterWsBundle::disabled(),
    };

    let disarm_hits = Arc::new(AtomicUsize::new(0));
    struct MockFlatArcus {
        disarms: Arc<AtomicUsize>,
    }
    impl ArcusFlattenOps for MockFlatArcus {
        async fn query_state(&self) -> anyhow::Result<(Decimal, usize)> {
            Ok((Decimal::ZERO, 0))
        }
        async fn cancel_all(&self) -> anyhow::Result<()> {
            Ok(())
        }
        async fn fetch_book(&mut self, _now_ms: u64) -> anyhow::Result<NormalizedLegBook> {
            anyhow::bail!("Arcus is flat; book should not be fetched")
        }
        async fn place_ioc(
            &self,
            _is_buy: bool,
            _qty: Decimal,
            _px: Decimal,
            _cid: &str,
        ) -> anyhow::Result<()> {
            anyhow::bail!("Arcus is flat; IOC should not be placed")
        }
        async fn disarm_dms(&self) -> anyhow::Result<()> {
            self.disarms.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
    }

    let mut arc_ops = MockFlatArcus {
        disarms: Arc::clone(&disarm_hits),
    };
    let (report, flat_verified) = run_flatten_with_ops(
        &cfg,
        &handles,
        &lt_trading,
        &lt_url,
        &mut arc_ops,
        &aleph_domain::SystemClock,
    )
    .await
    .unwrap();
    srv.abort();

    assert!(flat_verified, "report={report}");
    assert_eq!(report["attempts"], 2, "report={report}");
    assert_eq!(send_hits.load(Ordering::Acquire), 2);
    assert_eq!(ob_hits.load(Ordering::Acquire), 2);
    assert_eq!(disarm_hits.load(Ordering::Acquire), 1);
    assert!(tracker.confirmed_position().abs() < 1e-9);
    assert!(tracker.reduce_only_pending_exposure(OrderSide::Sell) < 1e-9);
}

#[test]
fn decoupled_min_order_size_blocks_sub_minimum_arcus_partial_exit() {
    use super::preflight::build_arcus_basis_constraints;
    use crate::strategy::basis_core::BasisMarketContext;
    use crate::strategy::sequential_basis::{
        SequentialAction, SequentialBasisEngine, SequentialBooksInput,
    };

    let mut cfg = arcus_cfg();
    cfg.exit_bp = 0.0;
    let mut mkt = sample_arcus_market();
    mkt.step_size = dec("0.0000001");
    mkt.min_order_size = dec("0.01");
    let c7 = build_arcus_lighter_constraints(&mkt, 3, 2).unwrap();
    let basis_c = build_arcus_basis_constraints(&mkt, &c7);

    let now_ms = 1_700_000_001_000_u64;
    let mut engine =
        SequentialBasisEngine::with_basis_constraints(cfg.clone(), c7, basis_c, 88, 1).unwrap();
    engine.reconcile_positions(dec("0.005"), dec("-0.005"), now_ms, now_ms, now_ms);

    let arc_b = leg_book(now_ms + 50, "100.35", "100.40");
    let lt_b = leg_book(now_ms + 50, "99.95", "100.00");
    let dl = crate::daily_loss::DailyLossGuard::open(
        None,
        cfg.daily_loss_limit_pct,
        100.0,
        crate::daily_loss::utc_day_now(),
    )
    .unwrap();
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
        matches!(act, SequentialAction::Hold { .. }),
        "sub-minOrderSize Arcus partial exit must hold cleanly, got {act:?}"
    );
    let mut degraded = SequentialBasisEngine::new(cfg, c7, 88, 1).unwrap();
    degraded.reconcile_positions(dec("0.005"), dec("-0.005"), now_ms, now_ms, now_ms);
    let degraded_act = degraded.on_books_with_context(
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
        matches!(degraded_act, SequentialAction::DispatchLeg1 { .. }),
        "without min_order_size wiring, BasisCore would emit sub-minOrderSize leg1: {degraded_act:?}"
    );
}
