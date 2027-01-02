use super::*;

#[test]
fn cancel_receipt_must_confirm_business_success() {
    for (http, status, reason, ok) in [
        (200, "canceled", None, true),
        (200, "rejected", None, false),
        (200, "success", Some("denied"), false),
        (202, "accepted", None, false),
        (200, "unrecognized", None, false),
    ] {
        let receipt = OrderReceipt {
            http_status: http,
            status: status.into(),
            order_id: None,
            client_id: None,
            rejection_reason: reason.map(str::to_owned),
        };
        let confirmed = receipt.confirm_cancel().is_ok();
        assert_eq!(confirmed, ok);
        #[cfg(feature = "legacy-routes")]
        {
            use crate::strategy::arcus_xyz_basis::{ShutdownDisposition, classify_shutdown};
            assert_eq!(
                matches!(
                    classify_shutdown(confirmed, Ok((0, 0)), Ok((Decimal::ZERO, Decimal::ZERO))),
                    ShutdownDisposition::Clean
                ),
                ok
            );
        }
    }
}

#[test]
fn cancel_all_ack_matrix_accepts_202_and_200_acks_and_rejects_errors() {
    for (http, status, reason, ok) in [
        (202, "CANCEL_ALL_ACKNOWLEDGED", None, true),
        (202, "ACK", None, true),
        (202, "accepted", None, true),
        (200, "CANCEL_ALL_ACKNOWLEDGED", None, true),
        (200, "canceled", None, true),
        (200, "success", None, true),
        (202, "REJECTED", None, false),
        (200, "REJECTED", None, false),
        (202, "CANCEL_ALL_ACKNOWLEDGED", Some("denied"), false),
        (200, "unrecognized", None, false),
        (202, "unrecognized", None, false),
        (500, "ACK", None, false),
    ] {
        let receipt = OrderReceipt {
            http_status: http,
            status: status.into(),
            order_id: None,
            client_id: None,
            rejection_reason: reason.map(str::to_owned),
        };
        let res = receipt.confirm_cancel_ack();
        assert_eq!(res.is_ok(), ok, "case ({http}, {status}, {reason:?})");
        if let Err(err) = res {
            let msg = err.to_string();
            assert!(msg.contains("http_status="), "{msg}");
            assert!(msg.contains("status="), "{msg}");
        }
    }
}

#[tokio::test]
async fn cancel_all_acknowledged_http_roundtrip_handles_202_ack_rejection_and_429() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trading = local_client(&listener);
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let (socket, line, _, body) = read_request(socket).await;
        assert_eq!(
            line,
            format!("POST /v1/cancelAllOrders?address={ADDRESS} HTTP/1.1\r\n")
        );
        let req_json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(req_json["marketId"], 16);
        respond(
            socket,
            "202 Accepted",
            json!({ "status": "CANCEL_ALL_ACKNOWLEDGED" }),
        )
        .await;

        let (socket, _) = listener.accept().await.unwrap();
        let (socket, _, _, _) = read_request(socket).await;
        respond(socket, "200 OK", json!({ "status": "CANCELED" })).await;

        let (socket, _) = listener.accept().await.unwrap();
        let (socket, _, _, _) = read_request(socket).await;
        respond(socket, "202 Accepted", json!({ "status": "REJECTED" })).await;

        let (socket, _) = listener.accept().await.unwrap();
        let (socket, _, _, _) = read_request(socket).await;
        respond(
            socket,
            "429 Too Many Requests",
            json!({
                "reason": "account_empty",
                "retryAfterMs": 1500,
                "error": "cancel pool exhausted"
            }),
        )
        .await;
    });

    trading.cancel_all_acknowledged(Some(16)).await.unwrap();
    trading.cancel_all_acknowledged(Some(16)).await.unwrap();

    let err_rej = trading.cancel_all_acknowledged(Some(16)).await.unwrap_err();
    let rej_msg = err_rej.to_string();
    assert!(rej_msg.contains("http_status=202"), "{rej_msg}");
    assert!(rej_msg.contains("REJECTED"), "{rej_msg}");

    let err_429 = trading.cancel_all_acknowledged(Some(16)).await.unwrap_err();
    assert!(matches!(
        err_429.downcast_ref::<ExecutionError>(),
        Some(ExecutionError::RateLimited {
            retry_after_ms: Some(1500),
            ..
        })
    ));
    server.await.unwrap();
}
