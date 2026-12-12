use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Default)]
pub(super) struct FakeVenueState {
    /// Overrides the fake `/api/v1/account` `account_type` (default Standard `0`).
    pub(super) rh_account_type: Option<serde_json::Value>,
    pub(super) arcus_equity: f64,
    pub(super) rh_equity: f64,
    pub(super) arcus_pos: f64,
    pub(super) rh_pos: f64,
    pub(super) rh_tx_time: u64,
    pub(super) rh_order_tx_time: Option<u64>,
    pub(super) rh_active_orders: usize,
    pub(super) arcus_open_orders: Vec<serde_json::Value>,
    pub(super) arcus_order_history: Vec<serde_json::Value>,
    pub(super) clear_open_orders_after_reads: Option<usize>,
    pub(super) open_orders_reads: usize,
    pub(super) arcus_order_lookup: HashMap<String, Vec<(u16, serde_json::Value)>>,
    pub(super) arcus_fills: Vec<serde_json::Value>,
    pub(super) next_place_responses: VecDeque<(u16, serde_json::Value)>,
    pub(super) next_cancel_responses: VecDeque<(u16, serde_json::Value)>,
    pub(super) next_cancel_all_responses: VecDeque<(u16, serde_json::Value)>,
    pub(super) next_fills_status: Option<(u16, serde_json::Value)>,
    pub(super) next_schedule_responses: VecDeque<(u16, serde_json::Value)>,
    pub(super) next_rh_send_tx: VecDeque<(u16, serde_json::Value)>,
    pub(super) next_rh_active_orders: VecDeque<(u16, serde_json::Value)>,
    pub(super) disarm_calls: usize,
    pub(super) arm_calls: usize,
    pub(super) cancel_all_calls: usize,
    pub(super) publish_maker_cancel_proofs: bool,
    pub(super) cancel_proof_updated_at_us: Option<u64>,
    pub(super) rh_bbo_calls: usize,
    pub(super) seen_paths: Vec<String>,
    pub(super) seen_arcus_places: Vec<serde_json::Value>,
    pub(super) seen_rh_send_txs: Vec<serde_json::Value>,
    pub(super) fail_disarm: bool,
    pub(super) rh_fill_qty_on_send: f64,
    pub(super) omit_rh_order_history: bool,
    pub(super) advance_rh_tx_on_send: bool,
    pub(super) rh_send_tx_bump_ms: u64,
    pub(super) exclusive_fills_to: bool,
}

pub(super) struct FakeVenueHandle {
    pub(super) base_url: String,
    pub(super) state: Arc<tokio::sync::Mutex<FakeVenueState>>,
    pub(super) task: tokio::task::JoinHandle<()>,
}

impl Drop for FakeVenueHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(super) async fn spawn_fake_venue(initial: FakeVenueState) -> FakeVenueHandle {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = Arc::new(tokio::sync::Mutex::new(initial));
    let st = state.clone();

    let task = tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                break;
            };
            let st_conn = st.clone();
            tokio::spawn(async move {
                let mut reader = tokio::io::BufReader::new(socket);
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                    return;
                }
                let parts: Vec<&str> = req_line.split_whitespace().collect();
                let method = parts.first().copied().unwrap_or("");
                let target = parts.get(1).copied().unwrap_or("/");
                let (path, query) = target.split_once('?').unwrap_or((target, ""));

                let mut content_len = 0_usize;
                loop {
                    let mut hdr = String::new();
                    if reader.read_line(&mut hdr).await.unwrap_or(0) == 0 || hdr == "\r\n" {
                        break;
                    }
                    if let Some((k, v)) = hdr.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body_bytes = vec![0_u8; content_len];
                if content_len > 0 {
                    let _ = reader.read_exact(&mut body_bytes).await;
                }
                let body_json: serde_json::Value =
                    serde_json::from_slice(&body_bytes).unwrap_or_else(|_| json!({}));

                let (status_code, resp_json) =
                    handle_fake_request(&st_conn, method, target, path, query, &body_json).await;

                let status_line = match status_code {
                    200 => "200 OK",
                    202 => "202 Accepted",
                    400 => "400 Bad Request",
                    404 => "404 Not Found",
                    405 => "405 Method Not Allowed",
                    429 => "429 Too Many Requests",
                    503 => "503 Service Unavailable",
                    _ => "500 Internal Server Error",
                };
                let payload = resp_json.to_string();
                let raw = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let mut sock = reader.into_inner();
                let _ = sock.write_all(raw.as_bytes()).await;
            });
        }
    });

    FakeVenueHandle {
        base_url: format!("http://{addr}"),
        state,
        task,
    }
}

async fn handle_fake_request(
    st_conn: &Arc<tokio::sync::Mutex<FakeVenueState>>,
    method: &str,
    target: &str,
    path: &str,
    query: &str,
    body_json: &serde_json::Value,
) -> (u16, serde_json::Value) {
    let mut s = st_conn.lock().await;
    s.seen_paths.push(format!("{method} {target}"));
    match (method, path) {
        ("GET", "/v1/openOrders") => {
            let body = json!({ "orders": s.arcus_open_orders });
            s.open_orders_reads += 1;
            if s.clear_open_orders_after_reads
                .is_some_and(|n| s.open_orders_reads >= n)
            {
                s.arcus_open_orders.clear();
            }
            (200, body)
        }
        ("GET", "/v1/orders") => (200, json!({ "orders": s.arcus_order_history })),
        ("GET", p) if p.starts_with("/v1/order/") => {
            let oid = p.trim_start_matches("/v1/order/");
            if let Some(q) = s.arcus_order_lookup.get_mut(oid)
                && !q.is_empty()
            {
                if q.len() > 1 {
                    q.remove(0)
                } else {
                    q[0].clone()
                }
            } else {
                (404, json!({ "error": "not found" }))
            }
        }
        ("GET", "/v1/fills") => {
            if let Some((code, val)) = s.next_fills_status.take() {
                (code, val)
            } else {
                let mut from_us = 0_u64;
                let mut to_us = u64::MAX;
                let mut limit = 1_000_usize;
                for kv in query.split('&') {
                    if let Some((k, v)) = kv.split_once('=') {
                        match k {
                            "from" => from_us = v.parse().unwrap_or(0),
                            "to" => to_us = v.parse().unwrap_or(u64::MAX),
                            "limit" => limit = v.parse().unwrap_or(1_000),
                            _ => {}
                        }
                    }
                }
                let mut filtered: Vec<serde_json::Value> = s
                    .arcus_fills
                    .iter()
                    .filter(|f| {
                        let ts = f["createdAt"].as_u64().unwrap_or(0);
                        if s.exclusive_fills_to {
                            ts >= from_us && ts < to_us
                        } else {
                            ts >= from_us && ts <= to_us
                        }
                    })
                    .cloned()
                    .collect();
                filtered.sort_by(|a, b| {
                    b["createdAt"]
                        .as_u64()
                        .unwrap_or(0)
                        .cmp(&a["createdAt"].as_u64().unwrap_or(0))
                });
                filtered.truncate(limit);
                (200, json!({ "fills": filtered }))
            }
        }
        ("GET", "/v1/positions") => {
            let mut map = serde_json::Map::new();
            if s.arcus_pos.abs() > 1e-12 {
                map.insert(
                    "1".to_owned(),
                    json!({
                        "marketId": 1,
                        "marketDisplayName": "NVDA-USD",
                        "side": if s.arcus_pos >= 0.0 { "LONG" } else { "SHORT" },
                        "size": s.arcus_pos.to_string(),
                    }),
                );
            }
            (200, json!({ "positions": map }))
        }
        ("GET", "/v1/account") => (
            200,
            json!({
                "accountIndex": 0,
                "address": "0x1111111111111111111111111111111111111111",
                "netQuoteBalance": s.arcus_equity.to_string(),
                "equity": s.arcus_equity.to_string(),
                "freeCollateral": s.arcus_equity.to_string(),
                "sequenceNumber": 1
            }),
        ),
        ("POST", "/v1/placeOrder") => {
            s.seen_arcus_places.push(body_json.clone());
            if let Some(pair) = s.next_place_responses.pop_front() {
                pair
            } else {
                let cid = body_json["clientId"].as_str().unwrap_or("cid");
                (
                    202,
                    json!({
                        "orderId": format!("oid-{cid}"),
                        "clientId": cid,
                        "status": "ACK"
                    }),
                )
            }
        }
        ("POST", "/v1/cancelOrder") => {
            if let Some(pair) = s.next_cancel_responses.pop_front() {
                pair
            } else {
                (200, json!({ "status": "canceled" }))
            }
        }
        ("POST", "/v1/cancelAllOrders") => {
            s.cancel_all_calls += 1;
            if s.publish_maker_cancel_proofs {
                for req in s.seen_arcus_places.clone() {
                    let cid = req["clientId"].as_str().unwrap();
                    let oid = format!("oid-{cid}");
                    let now_us = s.cancel_proof_updated_at_us.unwrap_or_else(|| {
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap()
                            .as_micros() as u64
                    });
                    let row = json!({"orderId":oid,"clientId":cid,"marketId":1,"side":req["side"],
                        "status":"CANCELED","price":req["price"],"originalSize":req["quantity"],
                        "remainingSize":req["quantity"],"updatedAt":now_us});
                    s.arcus_order_lookup.insert(oid, vec![(200, row.clone())]);
                    s.arcus_order_history.push(row);
                }
            }
            if let Some(pair) = s.next_cancel_all_responses.pop_front() {
                pair
            } else {
                (200, json!({ "status": "canceled" }))
            }
        }
        ("POST", "/v1/scheduleCancel") => {
            if let Some(pair) = s.next_schedule_responses.pop_front() {
                pair
            } else if body_json.get("time").is_none() || body_json["time"].is_null() {
                s.disarm_calls += 1;
                if s.fail_disarm {
                    (500, json!({ "error": "disarm failed" }))
                } else {
                    (
                        200,
                        json!({
                            "address": body_json["address"],
                            "accountIndex": body_json["accountIndex"],
                            "marketId": body_json["marketId"],
                            "time": null,
                            "status": "disarmed"
                        }),
                    )
                }
            } else {
                s.arm_calls += 1;
                (
                    200,
                    json!({
                        "address": body_json["address"],
                        "accountIndex": body_json["accountIndex"],
                        "marketId": body_json["marketId"],
                        "time": body_json["time"],
                        "status": "scheduled"
                    }),
                )
            }
        }
        ("GET", "/api/v1/orderBookOrders") => {
            s.rh_bbo_calls += 1;
            (500, json!({ "error": "unexpected REST BBO poll" }))
        }
        ("GET", "/api/v1/accountActiveOrders") => {
            if let Some(pair) = s.next_rh_active_orders.pop_front() {
                pair
            } else {
                let orders: Vec<serde_json::Value> = (0..s.rh_active_orders)
                    .map(|i| json!({ "order_index": i + 1 }))
                    .collect();
                (200, json!({ "code": 200, "orders": orders }))
            }
        }
        ("GET", "/api/v1/account") => {
            let sign = if s.rh_pos >= 0.0 { 1 } else { -1 };
            (
                200,
                json!({
                    "code": 200,
                    "accounts": [{
                        "index": 1,
                        "account_type": s.rh_account_type.clone().unwrap_or(json!(0)),
                        "collateral": s.rh_equity.to_string(),
                        "total_asset_value": s.rh_equity.to_string(),
                        "transaction_time": s.rh_tx_time,
                        "positions": [{
                            "market_id": 15,
                            "symbol": "NVDA",
                            "sign": sign,
                            "position": s.rh_pos.abs().to_string(),
                            "unrealized_pnl": "0"
                        }]
                    }]
                }),
            )
        }
        ("GET", "/api/v1/accountOrders") => {
            let mut rows = Vec::new();
            if s.rh_active_orders == 0 && !s.omit_rh_order_history {
                for req in &s.seen_rh_send_txs {
                    let filled = s.rh_fill_qty_on_send;
                    rows.push(json!({"client_order_index":req["coi"], "market_index":15, "owner_account_index":1,
                        "filled_base_amount":filled.to_string(), "filled_quote_amount":(filled*req["price"].as_f64().unwrap()).to_string(),
                        "transaction_time": s.rh_order_tx_time.unwrap_or(s.rh_tx_time),"status":if filled>0.0 {"filled"} else {"canceled"}}));
                }
            }
            (200, json!(rows))
        }
        ("POST", "/api/v1/sendTx") => {
            s.seen_rh_send_txs.push(body_json.clone());
            if let Some(pair) = s.next_rh_send_tx.pop_front() {
                pair
            } else {
                let sgn = if body_json["side"] == "buy" {
                    1.0
                } else {
                    -1.0
                };
                let q = s.rh_fill_qty_on_send;
                let adv_tx = s.advance_rh_tx_on_send;
                let bump_ms = s.rh_send_tx_bump_ms;
                if bump_ms > 0 {
                    s.rh_active_orders += 1;
                    let delayed_st = st_conn.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(bump_ms)).await;
                        let mut ds = delayed_st.lock().await;
                        if q > 0.0 {
                            ds.rh_pos += sgn * q;
                        }
                        if adv_tx {
                            ds.rh_tx_time += 10;
                        }
                        ds.rh_active_orders = ds.rh_active_orders.saturating_sub(1);
                    });
                } else {
                    if q > 0.0 {
                        s.rh_pos += sgn * q;
                    }
                    if adv_tx {
                        s.rh_tx_time += 10;
                    }
                }
                (200, json!({ "code": 200, "tx_hash": "0xrh" }))
            }
        }
        _ => (404, json!({ "error": "unknown route" })),
    }
}
