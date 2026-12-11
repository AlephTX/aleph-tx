use super::*;
use crate::exchanges::hyperliquid::{Network as HlNetwork, private_ws::HyperliquidPrivateWsEvent};
use crate::strategy::sequential_basis::EntropyLighterConfig;
use crate::telemetry_sink::basis::MAX_PENDING_HL_FILLS;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

fn dec(raw: &str) -> Decimal {
    raw.parse().unwrap()
}

fn open_test_telemetry(dir: &std::path::Path) -> BasisTelemetry {
    let cfg = EntropyLighterConfig {
        hl_dex: "io".into(),
        hl_coin: "io:NVDA".into(),
        lighter_market_id: 37,
        ..Default::default()
    };
    BasisTelemetry::open_with_primary_account_id(
        dir,
        &cfg,
        110_001,
        Some("0xAbCdEf0123456789aBcDeF0123456789AbCdEf01"),
        8,
        1000.0,
    )
    .unwrap()
}

fn read_basis_fills(dir: &std::path::Path) -> Vec<serde_json::Value> {
    let file = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .find(|e| e.path().extension().is_some_and(|ext| ext == "jsonl"))
        .unwrap()
        .path();
    std::fs::read_to_string(file)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|v| v["type"] == "basis_fill")
        .collect()
}

fn sample_fill(oid: u64, tid: u64, cloid: &str, sz: &str, px: &str, fee: &str) -> UserFill {
    UserFill {
        coin: "io:NVDA".to_owned(),
        px: px.to_owned(),
        sz: sz.to_owned(),
        side: "B".to_owned(),
        time: 1_700_000_001_000 + tid,
        oid,
        tid,
        fee: fee.to_owned(),
        fee_token: Some("USDC".to_owned()),
        crossed: false,
        cloid: Some(cloid.to_owned()),
        closed_pnl: None,
    }
}

async fn spawn_user_fills_mock_server(body: String) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            hits_bg.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });
    (format!("http://{addr}"), hits)
}

#[tokio::test]
async fn delayed_split_ws_user_fills_are_retried_and_flushed() {
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let sink = open_test_telemetry(&dir);
    let (tx, rx) = mpsc::channel(16);
    let hl_ws = SharedHlPrivateWs::from_rx_for_test(rx, "io:NVDA");

    assert!(!record_or_enqueue_hl_fills(
        &sink,
        Some(&hl_ws),
        "io:NVDA",
        901,
        "0x0001",
        true,
        dec("1.0"),
        10_000,
    ));
    assert_eq!(sink.pending_hl_fill_count(), 1);

    let n1 = hl_ws.notified();
    tokio::pin!(n1);
    n1.as_mut().enable();
    tx.send(HyperliquidPrivateWsEvent::UserFills {
        connection_epoch: 1,
        is_snapshot: false,
        fills: vec![sample_fill(901, 11, "0x0001", "0.4", "130.0", "0.01")],
    })
    .await
    .unwrap();
    n1.await;
    assert_eq!(flush_pending_hl_fills_from_ws(&sink, Some(&hl_ws)), 0);
    assert_eq!(sink.pending_hl_fill_count(), 1);

    let n2 = hl_ws.notified();
    tokio::pin!(n2);
    n2.as_mut().enable();
    tx.send(HyperliquidPrivateWsEvent::UserFills {
        connection_epoch: 1,
        is_snapshot: false,
        fills: vec![sample_fill(901, 12, "0x0001", "0.6", "130.2", "0.02")],
    })
    .await
    .unwrap();
    n2.await;
    assert_eq!(flush_pending_hl_fills_from_ws(&sink, Some(&hl_ws)), 1);
    assert_eq!(sink.pending_hl_fill_count(), 0);

    sink.stopped().await;
    let rows = read_basis_fills(&dir);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["trade_id"], "11");
    assert_eq!(rows[1]["trade_id"], "12");
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn rest_user_fills_fallback_respects_waf_breaker_and_emits_verified_fills() {
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let sink = open_test_telemetry(&dir);
    let acct = "0xabcdef0123456789abcdef0123456789abcdef01";
    let body = serde_json::json!([{
        "coin": "io:NVDA",
        "px": "131.0",
        "sz": "0.5",
        "side": "B",
        "time": 1_700_000_002_000_u64,
        "oid": 902,
        "tid": 21,
        "fee": "-0.005",
        "feeToken": "USDC",
        "crossed": false,
        "cloid": "0x0002"
    }])
    .to_string();
    let (url, hits) = spawn_user_fills_mock_server(body).await;
    let hl_info = HyperliquidInfo::new(HlNetwork::Mainnet)
        .unwrap()
        .with_test_url(url);

    assert!(!record_or_enqueue_hl_fills(
        &sink,
        None,
        "io:NVDA",
        902,
        "0x0002",
        true,
        dec("0.5"),
        20_000,
    ));
    assert_eq!(sink.pending_hl_fill_count(), 1);

    let tripped_breaker = RestWafCircuitBreaker::new();
    tripped_breaker.trip("waf test", 20_000);
    assert_eq!(
        flush_pending_hl_fills_via_rest(&sink, &hl_info, acct, None, &tripped_breaker, 20_100)
            .await,
        0
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    assert_eq!(sink.pending_hl_fill_count(), 1);

    let open_breaker = RestWafCircuitBreaker::new();
    assert_eq!(
        flush_pending_hl_fills_via_rest(&sink, &hl_info, acct, None, &open_breaker, 22_500).await,
        1
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(sink.pending_hl_fill_count(), 0);

    sink.stopped().await;
    let rows = read_basis_fills(&dir);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["evidence_source"], "hl_user_fills");
    assert_eq!(rows[0]["fee_amount"], "-0.005");
    assert_eq!(rows[0]["fee_asset"], "USDC");
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn shutdown_drain_wakes_on_ws_before_rest_and_falls_back_when_ws_absent() {
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let sink = open_test_telemetry(&dir);
    let (tx, rx) = mpsc::channel(16);
    let hl_ws = SharedHlPrivateWs::from_rx_for_test(rx, "io:NVDA");
    let (url, hits) = spawn_user_fills_mock_server("[]".to_owned()).await;
    let hl_info = HyperliquidInfo::new(HlNetwork::Mainnet)
        .unwrap()
        .with_test_url(url);
    let acct = "0xabcdef0123456789abcdef0123456789abcdef01";

    assert!(!record_or_enqueue_hl_fills(
        &sink,
        Some(&hl_ws),
        "io:NVDA",
        903,
        "0x0003",
        true,
        dec("0.25"),
        30_000,
    ));
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = tx
            .send(HyperliquidPrivateWsEvent::UserFills {
                connection_epoch: 1,
                is_snapshot: false,
                fills: vec![sample_fill(903, 31, "0x0003", "0.25", "132.0", "0.01")],
            })
            .await;
    });
    let mut poller = AsyncHlRestFillPoller::default();
    drain_pending_hl_fills_inner(
        &sink,
        Some(&hl_ws),
        &hl_info,
        acct,
        30_050,
        Duration::from_millis(500),
        Duration::from_millis(500),
        &mut poller,
    )
    .await;
    assert_eq!(sink.pending_hl_fill_count(), 0);
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    // Without WS, shutdown drain invokes REST fallback immediately.
    assert!(!record_or_enqueue_hl_fills(
        &sink,
        None,
        "io:NVDA",
        904,
        "0x0004",
        true,
        dec("0.1"),
        31_000,
    ));
    drain_pending_hl_fills_inner(
        &sink,
        None,
        &hl_info,
        acct,
        31_050,
        Duration::from_millis(50),
        Duration::from_millis(500),
        &mut poller,
    )
    .await;
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(sink.pending_hl_fill_count(), 1);
    sink.stopped().await;
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn pending_queue_dedups_evicts_expired_and_caps_capacity() {
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let sink = open_test_telemetry(&dir);

    assert!(!record_or_enqueue_hl_fills(
        &sink,
        None,
        "io:NVDA",
        1,
        "0x0001",
        true,
        dec("0.2"),
        1_000,
    ));
    assert!(!record_or_enqueue_hl_fills(
        &sink,
        None,
        "io:NVDA",
        1,
        "0x0001",
        true,
        dec("0.5"),
        1_200,
    ));
    assert_eq!(sink.pending_hl_fill_count(), 1);
    assert_eq!(
        sink.pending_hl_fills_snapshot()[0].terminal_size,
        dec("0.5")
    );
    assert_eq!(sink.pending_hl_fills_snapshot()[0].settled_ms, 1_000);

    evict_expired_pending_hl_fills(&sink, 1_000 + HL_FILL_PENDING_TTL_MS + 1);
    assert_eq!(sink.pending_hl_fill_count(), 0);

    for i in 1..=(MAX_PENDING_HL_FILLS as u64 + 5) {
        assert!(!record_or_enqueue_hl_fills(
            &sink,
            None,
            "io:NVDA",
            i,
            &format!("0x{i:04x}"),
            true,
            dec("0.1"),
            10_000 + i,
        ));
    }
    assert_eq!(sink.pending_hl_fill_count(), MAX_PENDING_HL_FILLS);
    assert_eq!(sink.pending_hl_fills_snapshot()[0].order_id, 6);

    sink.stopped().await;
    std::fs::remove_dir_all(dir).unwrap();
}

async fn spawn_delayed_user_fills_server(
    body: String,
    delay: Duration,
) -> (String, Arc<AtomicUsize>) {
    spawn_sequenced_user_fills_server(vec![body], delay).await
}

async fn spawn_sequenced_user_fills_server(
    bodies: Vec<String>,
    delay: Duration,
) -> (String, Arc<AtomicUsize>) {
    spawn_status_sequenced_user_fills_server(
        bodies.into_iter().map(|b| ("200 OK", b)).collect(),
        delay,
    )
    .await
}

async fn spawn_status_sequenced_user_fills_server(
    responses: Vec<(&'static str, String)>,
    delay: Duration,
) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);
    let responses = Arc::new(responses);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let idx = hits_bg.fetch_add(1, Ordering::SeqCst);
            let (status, body) = responses[idx.min(responses.len() - 1)].clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                tokio::time::sleep(delay).await;
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });
    (format!("http://{addr}"), hits)
}

#[tokio::test]
async fn slow_rest_fetch_never_stalls_main_loop_and_bounds_shutdown() {
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let sink = open_test_telemetry(&dir);
    let acct = "0xabcdef0123456789abcdef0123456789abcdef01";
    let body = serde_json::json!([{
        "coin": "io:NVDA",
        "px": "133.0",
        "sz": "0.5",
        "side": "B",
        "time": 1_700_000_003_000_u64,
        "oid": 905,
        "tid": 51,
        "fee": "0.015",
        "feeToken": "USDC",
        "crossed": false,
        "cloid": "0x0005"
    }])
    .to_string();
    let (url, hits) = spawn_delayed_user_fills_server(body, Duration::from_millis(220)).await;
    let hl_info = HyperliquidInfo::new(HlNetwork::Mainnet)
        .unwrap()
        .with_test_url(url);
    let mut poller = AsyncHlRestFillPoller::default();

    assert!(!record_or_enqueue_hl_fills(
        &sink,
        None,
        "io:NVDA",
        905,
        "0x0005",
        true,
        dec("0.5"),
        40_000,
    ));

    let t0 = std::time::Instant::now();
    flush_pending_hl_fills_inner(&sink, None, &hl_info, acct, 42_500, &mut poller).await;
    assert!(t0.elapsed() < Duration::from_millis(50));
    assert!(poller.in_flight.is_some());

    // Second loop tick (simulated 50ms sleep, and 5.1s later in exchange clock past cooldown)
    // while slow 220ms HTTP request is still in flight does not block or double-poll.
    tokio::time::sleep(Duration::from_millis(40)).await;
    let t1 = std::time::Instant::now();
    flush_pending_hl_fills_inner(&sink, None, &hl_info, acct, 47_600, &mut poller).await;
    assert!(t1.elapsed() < Duration::from_millis(50));
    assert!(poller.in_flight.is_some());
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    for _ in 0..40 {
        if !poller.in_flight.as_ref().is_some_and(|h| !h.is_finished()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    flush_pending_hl_fills_inner(&sink, None, &hl_info, acct, 47_900, &mut poller).await;
    assert_eq!(sink.pending_hl_fill_count(), 0);
    assert!(poller.in_flight.is_none());

    // Hanging REST server is bounded cleanly on shutdown without waiting for 10s client timeout.
    let (hang_url, _hang_hits) =
        spawn_delayed_user_fills_server("[]".to_owned(), Duration::from_secs(5)).await;
    let hang_info = HyperliquidInfo::new(HlNetwork::Mainnet)
        .unwrap()
        .with_test_url(hang_url);
    assert!(!record_or_enqueue_hl_fills(
        &sink,
        None,
        "io:NVDA",
        906,
        "0x0006",
        true,
        dec("0.2"),
        50_000,
    ));
    let t2 = std::time::Instant::now();
    drain_pending_hl_fills_inner(
        &sink,
        None,
        &hang_info,
        acct,
        50_100,
        Duration::from_millis(10),
        Duration::from_millis(80),
        &mut poller,
    )
    .await;
    assert!(t2.elapsed() < Duration::from_millis(400));
    assert_eq!(sink.pending_hl_fill_count(), 1);

    sink.stopped().await;
    let rows = read_basis_fills(&dir);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["trade_id"], "51");
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn shutdown_with_in_flight_hang_does_not_double_wait_or_retry() {
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let sink = open_test_telemetry(&dir);
    let acct = "0xabcdef0123456789abcdef0123456789abcdef01";
    let (hang_url, hang_hits) =
        spawn_delayed_user_fills_server("[]".to_owned(), Duration::from_secs(5)).await;
    let hang_info = HyperliquidInfo::new(HlNetwork::Mainnet)
        .unwrap()
        .with_test_url(hang_url);
    let mut poller = AsyncHlRestFillPoller::default();

    assert!(!record_or_enqueue_hl_fills(
        &sink,
        None,
        "io:NVDA",
        907,
        "0x0007",
        true,
        dec("0.2"),
        60_000,
    ));
    flush_pending_hl_fills_inner(&sink, None, &hang_info, acct, 62_500, &mut poller).await;
    assert!(poller.in_flight.is_some());

    let t0 = std::time::Instant::now();
    drain_pending_hl_fills_inner(
        &sink,
        None,
        &hang_info,
        acct,
        62_600,
        Duration::from_millis(10),
        Duration::from_millis(80),
        &mut poller,
    )
    .await;
    assert!(t0.elapsed() < Duration::from_millis(220));
    assert_eq!(hang_hits.load(Ordering::SeqCst), 1);
    assert!(poller.in_flight.is_none());
    assert_eq!(sink.pending_hl_fill_count(), 1);

    sink.stopped().await;
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn shutdown_issues_follow_up_rest_poll_only_for_fill_settled_after_in_flight_start() {
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let sink = open_test_telemetry(&dir);
    let acct = "0xabcdef0123456789abcdef0123456789abcdef01";
    let first_body = serde_json::json!([{
        "coin": "io:NVDA",
        "px": "133.0",
        "sz": "0.5",
        "side": "B",
        "time": 1_700_000_004_000_u64,
        "oid": 908,
        "tid": 61,
        "fee": "0.015",
        "feeToken": "USDC",
        "crossed": false,
        "cloid": "0x0008"
    }])
    .to_string();
    let second_body = serde_json::json!([
        {
            "coin": "io:NVDA",
            "px": "133.0",
            "sz": "0.5",
            "side": "B",
            "time": 1_700_000_004_000_u64,
            "oid": 908,
            "tid": 61,
            "fee": "0.015",
            "feeToken": "USDC",
            "crossed": false,
            "cloid": "0x0008"
        },
        {
            "coin": "io:NVDA",
            "px": "133.5",
            "sz": "0.3",
            "side": "A",
            "time": 1_700_000_004_100_u64,
            "oid": 909,
            "tid": 62,
            "fee": "0.010",
            "feeToken": "USDC",
            "crossed": false,
            "cloid": "0x0009"
        }
    ])
    .to_string();
    let (url, hits) =
        spawn_sequenced_user_fills_server(vec![first_body, second_body], Duration::from_millis(25))
            .await;
    let hl_info = HyperliquidInfo::new(HlNetwork::Mainnet)
        .unwrap()
        .with_test_url(url);
    let mut poller = AsyncHlRestFillPoller::default();

    assert!(!record_or_enqueue_hl_fills(
        &sink,
        None,
        "io:NVDA",
        908,
        "0x0008",
        true,
        dec("0.5"),
        70_000,
    ));
    flush_pending_hl_fills_inner(&sink, None, &hl_info, acct, 72_500, &mut poller).await;
    assert!(poller.in_flight.is_some());

    // Newer shutdown flatten fill settles at/after poll_started_ms (72_500).
    assert!(!record_or_enqueue_hl_fills(
        &sink,
        None,
        "io:NVDA",
        909,
        "0x0009",
        false,
        dec("0.3"),
        72_600,
    ));
    drain_pending_hl_fills_inner(
        &sink,
        None,
        &hl_info,
        acct,
        72_650,
        Duration::from_millis(10),
        Duration::from_millis(400),
        &mut poller,
    )
    .await;
    assert_eq!(sink.pending_hl_fill_count(), 0);
    assert!(poller.in_flight.is_none());
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    sink.stopped().await;
    let rows = read_basis_fills(&dir);
    assert_eq!(rows.len(), 2);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn shutdown_lighter_ws_fills_records_tx_hash_falls_back_to_coi_and_rejects_mismatch() {
    use crate::exchanges::lighter::private_ws::LighterWsFill;

    let make_fill = |tid: i64, coi: i64, tx_hash: Option<&str>| LighterWsFill {
        trade_id: tid,
        tx_hash: tx_hash.map(str::to_owned),
        trade_type: None,
        market_id: 37,
        size: dec("0.5"),
        price: dec("100"),
        usd_amount: None,
        ask_id: 1,
        bid_id: 2,
        ask_account_id: Some(9),
        bid_account_id: Some(8),
        ask_client_id: Some(1),
        bid_client_id: Some(coi),
        is_maker_ask: true,
        block_height: None,
        timestamp: 1_700_000_005_000,
        taker_fee: Some(100),
        maker_fee: None,
        transaction_time: Some(1_700_000_005_000),
    };

    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let sink = open_test_telemetry(&dir);

    let s1 = ShutdownSettledLighterFill {
        client_id: "c-hash".to_owned(),
        coi: 701,
        is_buy: true,
        filled_qty: dec("0.5"),
    };
    record_shutdown_lighter_ws_fills(&sink, &s1, &[make_fill(71, 701, Some("tx-shutdown-1"))]);

    let s2 = ShutdownSettledLighterFill {
        client_id: "c-coi".to_owned(),
        coi: 702,
        is_buy: true,
        filled_qty: dec("0.5"),
    };
    record_shutdown_lighter_ws_fills(&sink, &s2, &[make_fill(72, 702, None)]);

    // Contradictory tx_hash across fills for the same COI must fail closed.
    let s3 = ShutdownSettledLighterFill {
        client_id: "c-bad".to_owned(),
        coi: 703,
        is_buy: true,
        filled_qty: dec("1.0"),
    };
    record_shutdown_lighter_ws_fills(
        &sink,
        &s3,
        &[
            make_fill(73, 703, Some("tx-1")),
            make_fill(74, 703, Some("tx-2")),
        ],
    );

    sink.stopped().await;
    let rows = read_basis_fills(&dir);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["evidence_source"], "lighter_ws_fills");
    assert_eq!(rows[0]["order_id"], "tx-shutdown-1");
    assert_eq!(rows[0]["fee_source"], "rate_derived");
    assert_eq!(rows[1]["order_id"], "702");
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn shutdown_retries_in_flight_empty_index_lag_and_transient_http_error() {
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let sink = open_test_telemetry(&dir);
    let acct = "0xabcdef0123456789abcdef0123456789abcdef01";
    let fill_json = |oid: u64, tid: u64, cloid: &str| {
        serde_json::json!([{
            "coin": "io:NVDA", "px": "133.0", "sz": "0.5", "side": "B",
            "time": 1_700_000_006_000_u64 + tid, "oid": oid, "tid": tid,
            "fee": "0.015", "feeToken": "USDC", "crossed": false, "cloid": cloid
        }])
        .to_string()
    };

    // Case 1: in-flight poll returns [] due to /info indexing lag (`settled_ms < poll_started_ms`).
    let (u1, h1) = spawn_sequenced_user_fills_server(
        vec!["[]".to_owned(), fill_json(910, 81, "0x0010")],
        Duration::from_millis(20),
    )
    .await;
    let info1 = HyperliquidInfo::new(HlNetwork::Mainnet)
        .unwrap()
        .with_test_url(u1);
    let mut poller1 = AsyncHlRestFillPoller::default();
    assert!(!record_or_enqueue_hl_fills(
        &sink,
        None,
        "io:NVDA",
        910,
        "0x0010",
        true,
        dec("0.5"),
        80_000
    ));
    flush_pending_hl_fills_inner(&sink, None, &info1, acct, 82_500, &mut poller1).await;
    drain_pending_hl_fills_inner(
        &sink,
        None,
        &info1,
        acct,
        82_550,
        Duration::from_millis(5),
        Duration::from_millis(500),
        &mut poller1,
    )
    .await;
    assert_eq!(h1.load(Ordering::SeqCst), 2);
    assert_eq!(sink.pending_hl_fill_count(), 0);

    // Case 2: in-flight poll hits transient HTTP 502; shutdown retries once within deadline.
    let (u2, h2) = spawn_status_sequenced_user_fills_server(
        vec![
            ("502 Bad Gateway", "bad gateway".to_owned()),
            ("200 OK", fill_json(911, 82, "0x0011")),
        ],
        Duration::from_millis(20),
    )
    .await;
    let info2 = HyperliquidInfo::new(HlNetwork::Mainnet)
        .unwrap()
        .with_test_url(u2);
    let mut poller2 = AsyncHlRestFillPoller::default();
    assert!(!record_or_enqueue_hl_fills(
        &sink,
        None,
        "io:NVDA",
        911,
        "0x0011",
        true,
        dec("0.5"),
        90_000
    ));
    flush_pending_hl_fills_inner(&sink, None, &info2, acct, 92_500, &mut poller2).await;
    drain_pending_hl_fills_inner(
        &sink,
        None,
        &info2,
        acct,
        92_550,
        Duration::from_millis(5),
        Duration::from_millis(500),
        &mut poller2,
    )
    .await;
    assert_eq!(h2.load(Ordering::SeqCst), 2);
    assert_eq!(sink.pending_hl_fill_count(), 0);

    sink.stopped().await;
    assert_eq!(read_basis_fills(&dir).len(), 2);
    std::fs::remove_dir_all(dir).unwrap();
}
