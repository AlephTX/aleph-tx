use super::BasisTelemetry;
use crate::exchanges::arcus::{Fill, Side};
use crate::exchanges::hyperliquid::UserFill;
use crate::exchanges::lighter::private_ws::LighterWsFill;
use crate::strategy::arcus_xyz_basis::ArcusLegIntent;
use rust_decimal::Decimal;
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Debug, Serialize)]
pub(in crate::telemetry_sink) struct BasisFill {
    session_id: String,
    venue: &'static str,
    leg: &'static str,
    evidence_source: &'static str,
    account_id: String,
    market_id: String,
    order_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    order_id_source: Option<&'static str>,
    trade_id: String,
    client_order_id: String,
    side: &'static str,
    #[serde(with = "rust_decimal::serde::str")]
    size: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    price: Decimal,
    exchange_ts_ms: Option<u64>,
    quote_asset: Option<String>,
    #[serde(with = "rust_decimal::serde::str_option")]
    fee_amount: Option<Decimal>,
    fee_asset: Option<String>,
    #[serde(with = "rust_decimal::serde::str_option")]
    fee_usd: Option<Decimal>,
    fee_source: &'static str,
}

// Historical private trade frames use seconds; current Lighter trade timestamps use milliseconds.
// A transaction watermark may be in microseconds. Retain only plausible Unix epoch units.
fn lighter_fill_time_ms(fill: &LighterWsFill) -> Option<u64> {
    fn epoch_ms(raw: u64) -> Option<u64> {
        match raw {
            1_000_000_000..10_000_000_000 => raw.checked_mul(1_000),
            1_000_000_000_000..10_000_000_000_000 => Some(raw),
            1_000_000_000_000_000..10_000_000_000_000_000 => Some(raw / 1_000),
            _ => None,
        }
    }
    fill.transaction_time
        .and_then(epoch_ms)
        .or_else(|| u64::try_from(fill.timestamp).ok().and_then(epoch_ms))
}

impl BasisTelemetry {
    /// The caller has verified this account-scoped REST batch against the terminal order and position.
    pub(crate) fn verified_arcus_fills(
        &self,
        intent: &ArcusLegIntent,
        order_id: &str,
        terminal_size: Decimal,
        quote: &str,
        fills: &[Fill],
    ) {
        let Some(account) = self.primary_account else {
            return;
        };
        if order_id.trim().is_empty() || self.primary_market != u32::from(intent.market_id) {
            return;
        }
        let quote = quote.trim();
        if quote.is_empty() {
            return;
        }
        let quote = if quote.eq_ignore_ascii_case("USD") {
            "USD"
        } else {
            quote
        };
        let mut trades = BTreeMap::<&str, &Fill>::new();
        let mut total = Decimal::ZERO;
        for fill in fills
            .iter()
            .filter(|f| f.order_id == order_id || f.client_id.as_deref() == Some(&intent.client_id))
        {
            if fill.order_id != order_id
                || fill
                    .client_id
                    .as_deref()
                    .is_some_and(|id| id != intent.client_id)
                || fill.market_id != intent.market_id
                || fill.side != intent.side
                || fill.trade_id.trim().is_empty()
                || fill.size <= Decimal::ZERO
                || fill.price <= Decimal::ZERO
            {
                return;
            }
            if let Some(prev) = trades.insert(&fill.trade_id, fill) {
                if (prev.size, prev.price, prev.fee, prev.created_at)
                    != (fill.size, fill.price, fill.fee, fill.created_at)
                {
                    return;
                }
            } else if let Some(sum) = total.checked_add(fill.size) {
                total = sum;
            } else {
                return;
            }
        }
        if total != terminal_size {
            return;
        }
        // Arcus defines closedPnl in the quote currency, after deducting this per-fill fee.
        let mut fills: Vec<_> = trades.into_values().collect();
        fills.sort_by_key(|fill| fill.created_at);
        let rows = fills
            .into_iter()
            .map(|fill| {
                let fee_usd = (quote == "USD").then_some(fill.fee);
                BasisFill {
                    session_id: self.session_id.clone(),
                    venue: "arcus",
                    leg: "primary",
                    evidence_source: "arcus_order_fills",
                    account_id: account.to_string(),
                    market_id: intent.market_id.to_string(),
                    order_id: order_id.to_owned(),
                    order_id_source: None,
                    trade_id: fill.trade_id.clone(),
                    client_order_id: intent.client_id.clone(),
                    side: match fill.side {
                        Side::Buy => "buy",
                        Side::Sell => "sell",
                    },
                    size: fill.size,
                    price: fill.price,
                    exchange_ts_ms: (fill.created_at > 0).then_some(fill.created_at / 1_000),
                    quote_asset: Some(quote.to_owned()),
                    fee_amount: Some(fill.fee),
                    fee_asset: Some(quote.to_owned()),
                    fee_usd,
                    fee_source: if fee_usd.is_some() {
                        "reported"
                    } else {
                        "unknown"
                    },
                }
            })
            .collect();
        self.sink.send_basis_fills(rows);
    }

    /// Emit verified Lighter private WS fills matching `coi` when their summed size equals `terminal_size`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn verified_lighter_fills(
        &self,
        client_order_id: &str,
        coi: i64,
        is_buy: bool,
        terminal_size: Decimal,
        quote: &str,
        fills: &[LighterWsFill],
    ) -> bool {
        if coi <= 0 || client_order_id.trim().is_empty() || terminal_size <= Decimal::ZERO {
            return false;
        }
        let quote = quote.trim();
        if quote.is_empty() {
            return false;
        }
        let quote = if quote.eq_ignore_ascii_case("USD") {
            "USD"
        } else {
            quote
        };
        let expected_market = self.hedge_market;
        let mut trades = BTreeMap::<i64, &LighterWsFill>::new();
        let mut total = Decimal::ZERO;
        let mut order_index = None;
        for fill in fills {
            if fill.market_id != expected_market
                || fill.order_is_ask_for_account(self.hedge_account) != Some(!is_buy)
            {
                continue;
            }
            let fill_coi = if is_buy {
                fill.bid_client_id
            } else {
                fill.ask_client_id
            };
            if fill_coi != Some(coi) {
                continue;
            }
            let side_order = if is_buy { fill.bid_id } else { fill.ask_id };
            if side_order <= 0
                || order_index
                    .replace(side_order)
                    .is_some_and(|prev| prev != side_order)
                || fill.trade_id <= 0
                || fill.size <= Decimal::ZERO
                || fill.price <= Decimal::ZERO
            {
                return false;
            }
            if let Some(prev) = trades.insert(fill.trade_id, fill) {
                if (
                    prev.size,
                    prev.price,
                    prev.maker_fee,
                    prev.taker_fee,
                    prev.transaction_time,
                    prev.timestamp,
                    prev.is_maker_ask,
                    prev.tx_hash.as_deref(),
                ) != (
                    fill.size,
                    fill.price,
                    fill.maker_fee,
                    fill.taker_fee,
                    fill.transaction_time,
                    fill.timestamp,
                    fill.is_maker_ask,
                    fill.tx_hash.as_deref(),
                ) {
                    return false;
                }
            } else if let Some(sum) = total.checked_add(fill.size) {
                total = sum;
            } else {
                return false;
            }
        }
        if total != terminal_size {
            return false;
        }
        let mut verified: Vec<_> = trades.into_values().collect();
        verified.sort_by_key(|fill| {
            (
                fill.transaction_time.unwrap_or(0),
                fill.timestamp,
                fill.trade_id,
            )
        });
        let Some(order_index) = order_index else {
            return false;
        };
        let mut rows = Vec::with_capacity(verified.len());
        for fill in verified {
            let (fee_amount, fee_asset, fee_source) =
                match fill.fee_ppm_for_account(self.hedge_account) {
                    Some(ppm) => {
                        let Some(notional) = fill.size.checked_mul(fill.price) else {
                            return false;
                        };
                        let Some(est_fee) = Decimal::new(ppm, 6).checked_mul(notional) else {
                            return false;
                        };
                        (
                            Some(est_fee.normalize()),
                            Some(quote.to_owned()),
                            "rate_derived",
                        )
                    }
                    None => (None, None, "missing"),
                };

            let exchange_ts_ms = lighter_fill_time_ms(fill);
            rows.push(BasisFill {
                session_id: self.session_id.clone(),
                venue: "lighter",
                leg: "hedge",
                evidence_source: "lighter_ws_fills",
                account_id: self.hedge_account.to_string(),
                market_id: self.hedge_market.to_string(),
                order_id: order_index.to_string(),
                order_id_source: Some("venue_order_index"),
                trade_id: fill.trade_id.to_string(),
                client_order_id: client_order_id.to_owned(),
                side: if is_buy { "buy" } else { "sell" },
                size: fill.size,
                price: fill.price,
                exchange_ts_ms,
                quote_asset: Some(quote.to_owned()),
                fee_amount,
                fee_asset,
                fee_usd: None,
                fee_source,
            });
        }
        self.sink.send_basis_fills(rows)
    }

    /// Emit verified Hyperliquid `userFills` WS fills when their summed size equals `terminal_size`.
    pub(crate) fn verified_hl_fills(
        &self,
        expected_coin: &str,
        order_id: u64,
        client_order_id: &str,
        is_buy: bool,
        terminal_size: Decimal,
        fills: &[UserFill],
    ) -> bool {
        if !matches!(self.primary_venue, "entropy" | "trade_xyz")
            || order_id == 0
            || client_order_id.trim().is_empty()
            || terminal_size <= Decimal::ZERO
            || expected_coin.trim().is_empty()
        {
            return false;
        }
        let Some(account_id) = self.primary_account_id.as_ref() else {
            return false;
        };
        let expected_side = if is_buy { "B" } else { "A" };
        let mut trades = BTreeMap::<u64, (&UserFill, Decimal, Decimal, Decimal)>::new();
        let mut total = Decimal::ZERO;
        for fill in fills {
            if !fill.coin.eq_ignore_ascii_case(expected_coin)
                || (fill.oid != order_id && fill.cloid.as_deref() != Some(client_order_id))
            {
                continue;
            }
            if fill.oid != order_id
                || fill.cloid.as_deref().is_some_and(|c| c != client_order_id)
                || fill.tid == 0
                || fill.side != expected_side
            {
                return false;
            }
            let (Ok(sz), Ok(px), Ok(fee)) = (
                fill.sz.trim().parse::<Decimal>(),
                fill.px.trim().parse::<Decimal>(),
                fill.fee.trim().parse::<Decimal>(),
            ) else {
                return false;
            };
            if sz <= Decimal::ZERO || px <= Decimal::ZERO {
                return false;
            }
            if let Some((prev, prev_sz, prev_px, prev_fee)) =
                trades.insert(fill.tid, (fill, sz, px, fee))
            {
                if (
                    prev_sz,
                    prev_px,
                    prev_fee,
                    prev.time,
                    prev.fee_token.as_deref(),
                ) != (sz, px, fee, fill.time, fill.fee_token.as_deref())
                {
                    return false;
                }
            } else if let Some(sum) = total.checked_add(sz) {
                total = sum;
            } else {
                return false;
            }
        }
        if total != terminal_size {
            return false;
        }
        let mut verified: Vec<_> = trades.into_values().collect();
        verified.sort_by_key(|(fill, _, _, _)| (fill.time, fill.tid));
        let market_id = self.primary_market.to_string();
        let side_str = if is_buy { "buy" } else { "sell" };
        let rows = verified
            .into_iter()
            .map(|(fill, sz, px, fee)| BasisFill {
                session_id: self.session_id.clone(),
                venue: self.primary_venue,
                leg: "primary",
                evidence_source: "hl_user_fills",
                account_id: account_id.clone(),
                market_id: market_id.clone(),
                order_id: order_id.to_string(),
                order_id_source: None,
                trade_id: fill.tid.to_string(),
                client_order_id: client_order_id.to_owned(),
                side: side_str,
                size: sz.normalize(),
                price: px.normalize(),
                exchange_ts_ms: (fill.time > 0).then_some(fill.time),
                quote_asset: None,
                fee_amount: Some(fee.normalize()),
                fee_asset: fill
                    .fee_token
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
                fee_usd: None,
                fee_source: "unknown",
            })
            .collect();
        self.sink.send_basis_fills(rows)
    }
}

pub(crate) const MAX_PENDING_HL_FILLS: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingHlFill {
    pub(crate) coin: String,
    pub(crate) order_id: u64,
    pub(crate) client_order_id: String,
    pub(crate) is_buy: bool,
    pub(crate) terminal_size: Decimal,
    pub(crate) settled_ms: u64,
}

impl BasisTelemetry {
    pub(crate) fn enqueue_pending_hl_fill(&self, pending: PendingHlFill) {
        if !matches!(self.primary_venue, "entropy" | "trade_xyz")
            || self.primary_account_id.is_none()
            || pending.order_id == 0
            || pending.coin.trim().is_empty()
            || pending.client_order_id.trim().is_empty()
            || pending.terminal_size <= Decimal::ZERO
        {
            return;
        }
        let mut guard = self
            .pending_hl_fills
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.iter_mut().find(|item| {
            item.order_id == pending.order_id && item.client_order_id == pending.client_order_id
        }) {
            existing.terminal_size = existing.terminal_size.max(pending.terminal_size);
            existing.settled_ms = existing.settled_ms.min(pending.settled_ms);
            return;
        }
        if guard.len() >= MAX_PENDING_HL_FILLS
            && let Some(dropped) = guard.pop_front()
        {
            tracing::warn!(
                order_id = dropped.order_id,
                client_order_id = dropped.client_order_id,
                "pending HL fill telemetry queue reached capacity; dropping oldest entry"
            );
        }
        guard.push_back(pending);
    }

    pub(crate) fn pending_hl_fills_snapshot(&self) -> Vec<PendingHlFill> {
        self.pending_hl_fills
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    pub(crate) fn pending_hl_fill_count(&self) -> usize {
        self.pending_hl_fills
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    pub(crate) fn retain_pending_hl_fills<F>(&self, mut keep: F)
    where
        F: FnMut(&PendingHlFill) -> bool,
    {
        self.pending_hl_fills
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|item| keep(item));
    }

    pub(crate) fn remove_pending_hl_fill(&self, order_id: u64, client_order_id: &str) {
        self.retain_pending_hl_fills(|item| {
            !(item.order_id == order_id && item.client_order_id == client_order_id)
        });
    }
}
