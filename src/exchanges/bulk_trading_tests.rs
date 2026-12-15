use super::*;
use rust_decimal::Decimal;

/// Official golden vector from `Bulk-trade/bulk-keychain/tests/fixtures/wallet-mode-vectors.json`
/// (synthetic seed `[9u8; 32]`, Devnet, Limit BTC-USD Buy px=100 sz=1 GTC nonce=42).
#[test]
fn limit_order_signing_matches_official_bulk_keychain_golden_vector() {
    let signer = BulkSigner::from_seed_bytes([9u8; 32], BulkNetwork::Devnet);
    assert_eq!(
        signer.pubkey_base58(),
        "J2xccRtuG43drESLYznHhLhQkLTdfepcKYbiQ9BsJVaf"
    );

    let order = BulkLimitOrder {
        symbol: "BTC-USD".to_owned(),
        is_buy: true,
        price: Decimal::new(100, 0),
        size: Decimal::new(1, 0),
        tif: BulkTimeInForce::Gtc,
        reduce_only: false,
        iso: false,
    };

    let raw =
        serialize_limit_order_signing_bytes(&order, 42, signer.pubkey_bytes(), BulkNetwork::Devnet)
            .expect("serialize limit");
    assert_eq!(
        hex::encode(&raw),
        "01000000000000000100000007000000000000004254432d5553440100e40b540200000000e1f505000000000000000000002a00000000000000fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f61803"
    );

    let sig = signer.sign_raw_bytes(&raw);
    assert_eq!(
        sig,
        "4ETpH2FBx1GjvyAZaaBbsBBjiRGRCAwysEfFemPEuSzbjiC3tLDPqPKxsyJtry2SrHCHzwGkJ3XKcdRL9NK22Ah3"
    );

    let (payload, oid) = signer
        .build_signed_limit_payload(&order, signer.pubkey_base58(), 42)
        .expect("payload");
    assert_eq!(payload["signature"], sig);
    assert_eq!(payload["actions"][0]["l"]["c"], "BTC-USD");
    assert_eq!(payload["actions"][0]["l"]["tif"], "GTC");
    assert!(!oid.is_empty());
    assert_eq!(decode_base58_32(&oid).expect("valid 32B oid").len(), 32);
}

#[test]
fn base58_roundtrip_handles_leading_zeros_and_rejects_invalid_chars() {
    let bytes = [0u8, 0u8, 1u8, 255u8, 42u8];
    let enc = encode_base58(&bytes);
    assert!(enc.starts_with("11"));
    assert_eq!(decode_base58(&enc).expect("decode"), bytes);
    assert!(decode_base58("0OIl").is_err());
    assert!(decode_base58("").is_err());
}

#[test]
fn cancel_all_rejects_wildcard_and_serializes_cleanly() {
    let signer = BulkSigner::from_seed_bytes([9u8; 32], BulkNetwork::Mainnet);
    assert!(
        signer
            .build_signed_cancel_all_payload(&["*".to_owned()], signer.pubkey_base58(), 100)
            .is_err()
    );
    let payload = signer
        .build_signed_cancel_all_payload(&["MU-USD".to_owned()], signer.pubkey_base58(), 100)
        .expect("cancel_all");
    assert_eq!(payload["actions"][0]["cxa"]["c"][0], "MU-USD");
    assert!(payload["signature"].as_str().is_some());
}

#[test]
fn bulk_signer_and_trading_debug_never_expose_secret_key() {
    let seed = [0xab_u8; 32];
    let signer = BulkSigner::from_seed_bytes(seed, BulkNetwork::Mainnet);
    let trading =
        BulkTrading::new(signer.pubkey_base58().to_owned(), signer.clone(), None).expect("trading");
    let dbg_s = format!("{signer:?} {trading:?}");
    assert!(!dbg_s.contains("ababab"));
    assert!(dbg_s.contains(signer.pubkey_base58()));
}

#[test]
fn parse_order_response_classifies_filled_resting_rejected_and_ambiguous() {
    let filled = parse_order_response(
        &json!({"status":"ok","response":{"data":{"statuses":[{"filled":{"oid":"abc","totalSz":"0.5","avgPx":"128.4"}}]}}}),
        "pred".to_owned(),
    );
    assert_eq!(filled.status, BulkOrderStatus::Filled);
    assert_eq!(filled.order_id, "abc");
    assert_eq!(filled.filled_qty, Decimal::new(5, 1));
    assert_eq!(filled.avg_price, Some(Decimal::new(1284, 1)));

    let resting = parse_order_response(
        &json!({"status":"ok","response":{"data":{"statuses":[{"resting":{"oid":"rest1"}}]}}}),
        "pred".to_owned(),
    );
    assert_eq!(resting.status, BulkOrderStatus::Resting);
    assert_eq!(resting.order_id, "rest1");

    let rejected = parse_order_response(
        &json!({"status":"ok","response":{"data":{"statuses":[{"error":"insufficient margin"}]}}}),
        "pred".to_owned(),
    );
    assert_eq!(rejected.status, BulkOrderStatus::Rejected);

    let ambig = parse_order_response(&json!({"status":"ok"}), "pred".to_owned());
    assert_eq!(ambig.status, BulkOrderStatus::Uncertain);
}

#[test]
fn http_5xx_408_429_classify_as_uncertain_while_deterministic_4xx_rejects() {
    use reqwest::StatusCode;
    let body = json!({"error": "upstream timeout"});
    for code in [
        StatusCode::INTERNAL_SERVER_ERROR,
        StatusCode::BAD_GATEWAY,
        StatusCode::SERVICE_UNAVAILABLE,
        StatusCode::GATEWAY_TIMEOUT,
        StatusCode::REQUEST_TIMEOUT,
        StatusCode::TOO_MANY_REQUESTS,
    ] {
        let rec = classify_http_error_status(code, "pred".to_owned(), &body);
        assert_eq!(
            rec.status,
            BulkOrderStatus::Uncertain,
            "HTTP {} must be Uncertain, not Rejected",
            code.as_u16()
        );
    }
    for code in [
        StatusCode::BAD_REQUEST,
        StatusCode::UNAUTHORIZED,
        StatusCode::FORBIDDEN,
        StatusCode::UNPROCESSABLE_ENTITY,
    ] {
        let rec = classify_http_error_status(code, "pred".to_owned(), &body);
        assert_eq!(
            rec.status,
            BulkOrderStatus::Rejected,
            "HTTP {} should remain Rejected",
            code.as_u16()
        );
    }
}
