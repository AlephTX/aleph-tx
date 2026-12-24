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

    // Only documented gateway validation/auth failures (plus JSON 404 on cancel) prove rejection.
    // Non-JSON/proxy 404s and unexpected 404 on `/v1/placeOrder` stay fail-closed as `Uncertain`.
    if matches!(
        status,
        StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ) || (status == StatusCode::NOT_FOUND && path == "/v1/cancelOrder" && parsed.is_some())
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
