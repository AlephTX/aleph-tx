//! Pure frame parser and `(market_id, trade_id)` deduplicator for Lighter public trade WS.

use super::super::valid_market_id;
use super::LighterPublicTrade;
use serde::Deserialize;
use std::collections::{BTreeSet, HashSet, VecDeque};

const EPOCH_SECS_MIN: i64 = 1_000_000_000;
const EPOCH_SECS_MAX: i64 = 10_000_000_000;
const EPOCH_MS_MIN: i64 = 1_000_000_000_000;
const EPOCH_MS_MAX: i64 = 10_000_000_000_000;

/// Bounded FIFO deduplicator keyed by `(market_id, trade_id)` matching lakehouse identity rules.
pub(crate) struct TradeDedup {
    seen: HashSet<(i64, i64)>,
    order: VecDeque<(i64, i64)>,
    cap: usize,
}

impl TradeDedup {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            seen: HashSet::with_capacity(cap.min(1_024)),
            order: VecDeque::with_capacity(cap.min(1_024)),
            cap: cap.max(1),
        }
    }

    pub(crate) fn insert_if_new(&mut self, market_id: i64, trade_id: i64) -> bool {
        if trade_id <= 0 || !valid_market_id(market_id) || !self.seen.insert((market_id, trade_id))
        {
            return false;
        }
        self.order.push_back((market_id, trade_id));
        while self.order.len() > self.cap {
            if let Some(old) = self.order.pop_front() {
                self.seen.remove(&old);
            }
        }
        true
    }
}

pub(crate) fn normalize_trade_channel(raw: &str) -> String {
    raw.trim().replace(':', "/")
}

fn parse_trade_channel_market(raw_channel: &str) -> Option<i64> {
    let norm = normalize_trade_channel(raw_channel);
    let id = norm.strip_prefix("trade/")?.parse::<i64>().ok()?;
    valid_market_id(id).then_some(id)
}

fn parse_positive_f64_value(val: &serde_json::Value) -> Option<f64> {
    let parsed = match val {
        serde_json::Value::String(s) => s.trim().parse::<f64>().ok()?,
        serde_json::Value::Number(n) => n.as_f64()?,
        _ => return None,
    };
    (parsed.is_finite() && parsed > 0.0).then_some(parsed)
}

fn parse_trade_id_value(val: &serde_json::Value) -> Option<i64> {
    let id = match val {
        serde_json::Value::Number(n) => n.as_i64()?,
        serde_json::Value::String(s) => s.trim().parse::<i64>().ok()?,
        _ => return None,
    };
    (id > 0).then_some(id)
}

fn normalize_exchange_ts_ms(raw: Option<i64>) -> Option<u64> {
    match raw? {
        v if (EPOCH_MS_MIN..EPOCH_MS_MAX).contains(&v) => Some(v as u64),
        v if (EPOCH_SECS_MIN..EPOCH_SECS_MAX).contains(&v) => Some((v as u64) * 1_000),
        _ => None,
    }
}

#[derive(Debug, Deserialize)]
struct RawTradeFrame {
    #[serde(rename = "type", default)]
    msg_type: String,
    #[serde(default)]
    error: Option<serde_json::Value>,
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    trades: Vec<RawTradeRow>,
}

#[derive(Debug, Deserialize)]
struct RawTradeRow {
    #[serde(default)]
    trade_id: serde_json::Value,
    #[serde(default)]
    market_id: Option<i64>,
    #[serde(default)]
    timestamp: Option<i64>,
    #[serde(default)]
    price: serde_json::Value,
    #[serde(default)]
    size: serde_json::Value,
    #[serde(default)]
    is_maker_ask: Option<bool>,
}

#[derive(Debug, PartialEq)]
pub(crate) enum ParsedTradeFrame {
    Ping,
    Keepalive,
    Processed {
        became_ready: bool,
        prints: Vec<LighterPublicTrade>,
        skipped_invalid: u64,
        duplicates: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameProtocolError {
    InvalidJson,
    VenueError,
    UnexpectedChannel,
    UpdateBeforeSnapshot,
}

/// Parse one Lighter public WS frame with strict channel normalization, top-level error detection,
/// `subscribed/trade` dedup seeding, and fail-closed row validation.
pub(crate) fn parse_public_trade_frame(
    raw: &str,
    subscribed: &BTreeSet<i64>,
    acked: &mut BTreeSet<i64>,
    ready_emitted: &mut bool,
    dedup: &mut TradeDedup,
    received_at_ms: u64,
) -> std::result::Result<ParsedTradeFrame, FrameProtocolError> {
    let frame: RawTradeFrame =
        serde_json::from_str(raw).map_err(|_| FrameProtocolError::InvalidJson)?;
    if frame.msg_type == "error" || frame.error.as_ref().is_some_and(|v| !v.is_null()) {
        return Err(FrameProtocolError::VenueError);
    }
    match frame.msg_type.as_str() {
        "ping" => return Ok(ParsedTradeFrame::Ping),
        "pong" | "connected" => return Ok(ParsedTradeFrame::Keepalive),
        _ => {}
    }
    let is_snapshot = match frame.msg_type.as_str() {
        "subscribed/trade" => true,
        "update/trade" => false,
        _ => return Ok(ParsedTradeFrame::Keepalive),
    };
    let Some(ch_raw) = frame.channel.as_deref() else {
        return Err(FrameProtocolError::UnexpectedChannel);
    };
    let Some(ch_market) = parse_trade_channel_market(ch_raw) else {
        return Err(FrameProtocolError::UnexpectedChannel);
    };
    if !subscribed.contains(&ch_market) {
        return Err(FrameProtocolError::UnexpectedChannel);
    }

    if is_snapshot {
        for row in &frame.trades {
            if row.market_id == Some(ch_market)
                && let Some(tid) = parse_trade_id_value(&row.trade_id)
            {
                let _ = dedup.insert_if_new(ch_market, tid);
            }
        }
        acked.insert(ch_market);
        let became_ready = !*ready_emitted && acked.len() == subscribed.len();
        if became_ready {
            *ready_emitted = true;
        }
        return Ok(ParsedTradeFrame::Processed {
            became_ready,
            prints: Vec::new(),
            skipped_invalid: 0,
            duplicates: 0,
        });
    }

    if !acked.contains(&ch_market) {
        return Err(FrameProtocolError::UpdateBeforeSnapshot);
    }

    let mut prints = Vec::with_capacity(frame.trades.len());
    let mut skipped_invalid = 0_u64;
    let mut duplicates = 0_u64;
    for row in &frame.trades {
        if row.market_id != Some(ch_market) {
            skipped_invalid += 1;
            continue;
        }
        let Some(trade_id) = parse_trade_id_value(&row.trade_id) else {
            skipped_invalid += 1;
            continue;
        };
        let Some(is_maker_ask) = row.is_maker_ask else {
            skipped_invalid += 1;
            continue;
        };
        let (Some(price), Some(size)) = (
            parse_positive_f64_value(&row.price),
            parse_positive_f64_value(&row.size),
        ) else {
            skipped_invalid += 1;
            continue;
        };
        if !dedup.insert_if_new(ch_market, trade_id) {
            duplicates += 1;
            continue;
        }
        prints.push(LighterPublicTrade {
            trade_id,
            market_id: ch_market,
            price,
            size,
            is_buy_aggressor: is_maker_ask,
            exchange_ts_ms: normalize_exchange_ts_ms(row.timestamp),
            received_at_ms,
        });
    }
    Ok(ParsedTradeFrame::Processed {
        became_ready: false,
        prints,
        skipped_invalid,
        duplicates,
    })
}
