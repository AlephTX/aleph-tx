use super::{BasisTelemetry, Record};
use crate::exchanges::arcus::{Fill, Side};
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
    trade_id: String,
    client_order_id: String,
    side: &'static str,
    #[serde(with = "rust_decimal::serde::str")]
    size: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    price: Decimal,
    exchange_ts_ms: Option<u64>,
    quote_asset: String,
    #[serde(with = "rust_decimal::serde::str")]
    fee_amount: Decimal,
    fee_asset: String,
    #[serde(with = "rust_decimal::serde::str_option")]
    fee_usd: Option<Decimal>,
    fee_source: &'static str,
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
        for fill in fills {
            let fee_usd = (quote == "USD").then_some(fill.fee);
            self.sink.send(Record::BasisFill(BasisFill {
                session_id: self.session_id.clone(),
                venue: "arcus",
                leg: "primary",
                evidence_source: "arcus_order_fills",
                account_id: account.to_string(),
                market_id: intent.market_id.to_string(),
                order_id: order_id.to_owned(),
                trade_id: fill.trade_id.clone(),
                client_order_id: intent.client_id.clone(),
                side: match fill.side {
                    Side::Buy => "buy",
                    Side::Sell => "sell",
                },
                size: fill.size,
                price: fill.price,
                exchange_ts_ms: (fill.created_at > 0).then_some(fill.created_at / 1_000),
                quote_asset: quote.to_owned(),
                fee_amount: fill.fee,
                fee_asset: quote.to_owned(),
                fee_usd,
                fee_source: if fee_usd.is_some() {
                    "reported"
                } else {
                    "unknown"
                },
            }));
        }
    }
}
