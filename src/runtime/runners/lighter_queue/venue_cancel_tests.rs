//! Reconciliation reads use synthetic data and a loopback-only private HTTP endpoint.
use super::*;
use rust_decimal::Decimal;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const COI: i64 = 55;
const ACCOUNT: i64 = 7;
const EMPTY: &str = r#"{"code":200,"orders":[]}"#;

fn filled() -> HistoricalOrder {
    HistoricalOrder {
        client_order_index: COI,
        market_index: 0,
        owner_account_index: ACCOUNT,
        status: "filled".into(),
        filled_base_amount: Decimal::new(5, 1),
        filled_quote_amount: Some(Decimal::new(50, 0)),
        transaction_time: 99,
    }
}

#[test]
fn ws_and_rest_require_a_scoped_terminal_with_an_execution_watermark() {
    let lookup = |row| history_status(&[row], COI, ACCOUNT, 0);
    for row in [
        HistoricalOrder {
            owner_account_index: ACCOUNT + 1,
            ..filled()
        },
        HistoricalOrder {
            market_index: 1,
            ..filled()
        },
        HistoricalOrder {
            transaction_time: 0,
            ..filled()
        },
        HistoricalOrder {
            filled_base_amount: Decimal::ZERO,
            ..filled()
        },
        HistoricalOrder {
            filled_base_amount: -Decimal::ONE,
            ..filled()
        },
    ] {
        let result = lookup(row);
        assert!(result.is_err());
        assert!(matches!(
            cancel_from_lookup(result, "invalid".into()),
            CancelOutcome::Failed { .. }
        ));
    }
    assert!(history_status(&[filled(), filled()], COI, ACCOUNT, 0).is_err());
    assert_eq!(
        lookup(HistoricalOrder {
            client_order_index: COI + 1,
            ..filled()
        })
        .unwrap(),
        OrderLookupStatus::Unknown
    );
    assert_eq!(
        lookup(HistoricalOrder {
            status: "open".into(),
            ..filled()
        })
        .unwrap(),
        OrderLookupStatus::Live
    );
    for status in ["filled", "canceled-ioc"] {
        let verified = lookup(HistoricalOrder {
            status: status.into(),
            ..filled()
        });
        assert!(matches!(
            cancel_from_lookup(verified, "unresolved".into()),
            CancelOutcome::AlreadyTerminal {
                filled_qty: Some(0.5),
                avg_price: Some(100.0),
                ..
            }
        ));
    }
    let zero = HistoricalOrder {
        status: "canceled".into(),
        filled_base_amount: Decimal::ZERO,
        filled_quote_amount: None,
        transaction_time: 0,
        ..filled()
    };
    assert!(matches!(
        lookup(zero),
        Ok(OrderLookupStatus::Terminal {
            filled_qty: Some(0.0),
            avg_price: None,
            ..
        })
    ));
}

fn assert_limited(outcome: CancelOutcome) {
    let CancelOutcome::RateLimited {
        retry_after_ms,
        message,
    } = &outcome
    else {
        panic!("expected a rate limit");
    };
    assert_eq!(*retry_after_ms, 1_500);
    assert!(!message.contains("synthetic-marker"));
    assert!(
        batch_failure(outcome)
            .unwrap_err()
            .to_string()
            .contains("retry_after_ms=1500")
    );
}

#[test]
fn query_limits_outrank_not_found_and_are_never_immediate_retry_candidates() {
    for detail in [
        "429",
        "HTTP 429 synthetic-marker",
        "status=429",
        "code=23000",
        "already rejected: HTTP 429",
    ] {
        let err = anyhow::anyhow!("{detail}").context("order not found");
        assert_limited(cancel_from_lookup(Err(err), "not found".into()));
    }
    for status in [
        Ok(OrderLookupStatus::Unknown),
        Ok(OrderLookupStatus::Live),
        Ok(OrderLookupStatus::NotFoundOnVenue),
        Err(anyhow::anyhow!("invalid order index 429")),
        Err(anyhow::anyhow!("HTTP 405")),
    ] {
        let outcome = cancel_from_lookup(status, "still uncertain".into());
        assert_eq!(
            batch_failure(outcome).unwrap().as_deref(),
            Some("still uncertain")
        );
    }
    assert_eq!(batch_failure(CancelOutcome::Submitted).unwrap(), None);
}

async fn query_cancel(script: &[(&str, u16, &str)]) -> CancelOutcome {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let mut trading = LighterTrading::mock_multi_lane_test_client(&url, ACCOUNT, 7, None, None);
    trading.test_auth_token = Some("fixture-read-auth");
    let api = LiveLighterQueueApi {
        trading,
        ws: None,
        waf_breaker: RestWafCircuitBreaker::new(),
        http: build_http_client().unwrap(),
        base_url: "http://127.0.0.1:0",
        account_index: ACCOUNT,
        market_id: 0,
        symbol: "TEST".into(),
        last_verified_position: parking_lot::Mutex::default(),
        max_position_age: Duration::from_secs(5),
        clock: SystemClock,
    };
    let serve = async {
        for &(path, status, body) in script {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert!(line.starts_with(&format!("GET /api/v1/{path}?")));
            loop {
                line.clear();
                assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            let reply = format!(
                "HTTP/1.1 {status} fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            reader.get_mut().write_all(reply.as_bytes()).await.unwrap();
        }
    };
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(api.cancel_order(COI, None, 100), serve)
    })
    .await
    .unwrap();
    outcome
}

#[tokio::test]
async fn cancel_discovery_and_both_private_fallback_reads_propagate_limits() {
    let active = ("accountActiveOrders", 200, EMPTY);
    let history = ("accountOrders", 200, EMPTY);
    let limited = ("accountActiveOrders", 429, "synthetic-marker");
    let code = ("accountOrders", 200, r#"{"code":23000,"orders":[]}"#);
    assert_limited(query_cancel(&[limited]).await);
    assert_limited(query_cancel(&[active, ("accountOrders", 429, "synthetic-marker")]).await);
    assert_limited(query_cancel(&[active, code]).await);
    assert_limited(query_cancel(&[active, history, limited]).await);
    assert!(matches!(
        query_cancel(&[active, history, active]).await,
        CancelOutcome::Failed { .. }
    ));
}
