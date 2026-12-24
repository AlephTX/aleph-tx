use super::rest::ExecutionError;
use reqwest::StatusCode;

fn parse_ms(value: &serde_json::Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| {
            value
                .as_f64()
                .filter(|x| x.is_finite() && *x >= 0.0)
                .map(|x| x.ceil().min(u64::MAX as f64) as u64)
        })
        .or_else(|| {
            value
                .as_str()
                .and_then(|s| s.trim().parse::<f64>().ok())
                .filter(|x| x.is_finite() && *x >= 0.0)
                .map(|x| x.ceil().min(u64::MAX as f64) as u64)
        })
}

fn contains_code_token(haystack: &str, token: &str) -> bool {
    let bytes = haystack.as_bytes();
    let tbytes = token.as_bytes();
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(token) {
        let idx = start + rel;
        let end = idx + tbytes.len();
        let left_ok = idx == 0 || !is_ident(bytes[idx - 1]);
        let right_ok = end == bytes.len() || !is_ident(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        start = end;
    }
    false
}

fn is_explicit_cancel_order_not_found(
    parsed: Option<&serde_json::Value>,
    err_obj: Option<&serde_json::Map<String, serde_json::Value>>,
    parsed_message: Option<&str>,
) -> bool {
    let Some(root) = parsed.and_then(serde_json::Value::as_object) else {
        return false;
    };
    let candidates = [
        root.get("code").and_then(serde_json::Value::as_str),
        root.get("error").and_then(serde_json::Value::as_str),
        root.get("errorType").and_then(serde_json::Value::as_str),
        root.get("message").and_then(serde_json::Value::as_str),
        err_obj.and_then(|o| o.get("code").and_then(serde_json::Value::as_str)),
        err_obj.and_then(|o| o.get("type").and_then(serde_json::Value::as_str)),
        err_obj.and_then(|o| o.get("message").and_then(serde_json::Value::as_str)),
        parsed_message,
    ];
    candidates.into_iter().flatten().any(|text| {
        if contains_code_token(text, "ORDER_NOT_FOUND") {
            return true;
        }
        let low = text.to_ascii_lowercase();
        !contains_code_token(&low, "modify")
            && (contains_code_token(&low, "order not found")
                || contains_code_token(&low, "unknown order"))
    })
}

pub(super) fn classify_submit_error(
    path: &'static str,
    status: StatusCode,
    body_bytes: Option<&[u8]>,
    retry_after_header_ms: Option<u64>,
) -> ExecutionError {
    let parsed =
        body_bytes.and_then(|bytes| serde_json::from_slice::<serde_json::Value>(bytes).ok());
    let err_obj = parsed
        .as_ref()
        .and_then(|v| v.get("error"))
        .and_then(serde_json::Value::as_object);
    let field_str = |key: &str| -> Option<String> {
        parsed
            .as_ref()
            .and_then(|v| v.get(key))
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                err_obj
                    .and_then(|o| o.get(key))
                    .and_then(serde_json::Value::as_str)
            })
            .map(str::to_owned)
    };
    let parsed_message = field_str("error")
        .or_else(|| field_str("message"))
        .or_else(|| {
            err_obj
                .and_then(|o| o.get("type"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        });
    let parsed_error_type = field_str("errorType").or_else(|| {
        err_obj
            .and_then(|o| o.get("type"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    });
    let parsed_retry_after = parsed
        .as_ref()
        .and_then(|v| v.get("retryAfterMs"))
        .and_then(parse_ms)
        .or_else(|| {
            err_obj
                .and_then(|o| o.get("retryAfterMs"))
                .and_then(parse_ms)
        });

    if status == StatusCode::TOO_MANY_REQUESTS {
        let client_ids = parsed
            .as_ref()
            .and_then(|v| v.get("clientIds"))
            .and_then(serde_json::Value::as_array)
            .or_else(|| {
                err_obj
                    .and_then(|o| o.get("clientIds"))
                    .and_then(serde_json::Value::as_array)
            })
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let message = parsed_message
            .unwrap_or_else(|| "HTTP 429 Too Many Requests".to_owned())
            .chars()
            .take(240)
            .collect();
        return ExecutionError::RateLimited {
            path,
            reason: field_str("reason").unwrap_or_else(|| "unknown".to_owned()),
            retry_after_ms: parsed_retry_after.or(retry_after_header_ms),
            client_id: field_str("clientId"),
            client_ids,
            message,
        };
    }

    if parsed_error_type.as_deref() == Some("Transmission") {
        let message = parsed_message
            .unwrap_or_else(|| "OrderTransmissionFailed".to_owned())
            .chars()
            .take(240)
            .collect();
        return ExecutionError::TransmissionFailed { path, message };
    }

    // Only documented gateway validation/auth failures (plus explicit order-not-found JSON 404 on
    // `/v1/cancelOrder`) prove rejection. Generic/route-missing 404s, non-object JSON (`null`/`[]`),
    // non-JSON proxy 404s, and `/v1/placeOrder` 404s stay fail-closed as `Uncertain`.
    if matches!(
        status,
        StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ) || (status == StatusCode::NOT_FOUND
        && path == "/v1/cancelOrder"
        && is_explicit_cancel_order_not_found(parsed.as_ref(), err_obj, parsed_message.as_deref()))
    {
        let message = parsed_message
            .map(|m| m.chars().take(240).collect())
            .unwrap_or_else(|| "no exchange error detail".into());
        return ExecutionError::Rejected {
            path,
            status,
            message,
        };
    }

    ExecutionError::Uncertain {
        path,
        message: format!("HTTP {status}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_404_rejects_only_explicit_order_not_found_objects() {
        for generic in [
            "null",
            "[]",
            "{}",
            r#"{"message":"gateway route missing"}"#,
            r#"{"error":{"type":"NotFound","message":"route not found"}}"#,
            r#"{"error":{"message":"ORDER_NOT_FOUND_FOR_MODIFY"}}"#,
            r#"{"error":{"message":"unknown orderbook"}}"#,
            r#"{"message":"suborder not found"}"#,
            r#"{"error":{"message":"order not found for modify"}}"#,
        ] {
            let err = classify_submit_error(
                "/v1/cancelOrder",
                StatusCode::NOT_FOUND,
                Some(generic.as_bytes()),
                None,
            );
            assert!(
                matches!(err, ExecutionError::Uncertain { .. }),
                "generic 404 body `{generic}` must stay Uncertain, got {err:?}"
            );
        }

        for explicit in [
            r#"{"error":{"message":"ORDER_NOT_FOUND"}}"#,
            r#"{"code":"ORDER_NOT_FOUND","message":"order not found"}"#,
            r#"{"error":"unknown order"}"#,
        ] {
            let err = classify_submit_error(
                "/v1/cancelOrder",
                StatusCode::NOT_FOUND,
                Some(explicit.as_bytes()),
                None,
            );
            assert!(
                matches!(
                    err,
                    ExecutionError::Rejected {
                        status: StatusCode::NOT_FOUND,
                        ..
                    }
                ),
                "explicit cancel order-not-found `{explicit}` must classify as Rejected(404), got {err:?}"
            );
        }
    }
}
