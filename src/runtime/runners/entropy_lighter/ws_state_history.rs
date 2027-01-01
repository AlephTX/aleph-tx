//! Retain the transport of the actual history lookup. Re-reading readiness
//! after unlocking the WS session can misclassify a disconnect or reconnect.
use super::EntropyLighterWsBundle;
use crate::exchanges::lighter::trading::LighterTrading;
use crate::exchanges::lighter::trading::recovery::{HistoricalOrder, OrderState, order_state};
use anyhow::Result;

type History = Result<Vec<HistoricalOrder>>;

#[derive(Clone, Copy)]
pub(in crate::runtime::runners) enum HistoryRoute {
    Skipped,
    Ws,
    RestBlocked,
    Rest,
}

impl HistoryRoute {
    /// Completeness concerns the requested history only. A position
    /// watermark, open orders and the submitted quantity still need the
    /// regular, independent checks before a reservation can be released.
    pub(in crate::runtime::runners) fn diagnostic(
        self,
        result: &History,
        cois: &[i64],
        account: i64,
        market: i64,
    ) -> &'static str {
        let complete = || {
            result.as_ref().is_ok_and(|rows| {
                !cois.is_empty()
                    && rows.len() == cois.len()
                    && cois.iter().enumerate().all(|(n, &id)| {
                        id > 0
                            && !cois[..n].contains(&id)
                            && matches!(
                                order_state(rows, id, account, market),
                                Ok(OrderState::Terminal { .. })
                            )
                    })
            })
        };
        match self {
            Self::Skipped => "skipped",
            Self::RestBlocked => "rest_blocked",
            Self::Rest if result.is_err() => "rest_error",
            Self::Rest if complete() => "rest_complete",
            Self::Rest => "rest_gap",
            Self::Ws if complete() => "ws_complete",
            Self::Ws => "ws_gap",
        }
    }
}

impl EntropyLighterWsBundle {
    pub(in crate::runtime::runners) async fn lighter_historical_orders_ws_or_rest(
        &self,
        lt: &LighterTrading,
        cois: &[i64],
        now_ms: u64,
    ) -> History {
        self.lighter_history_with_route(lt, cois, now_ms).await.1
    }

    pub(in crate::runtime::runners) async fn lighter_history_with_route(
        &self,
        lt: &LighterTrading,
        cois: &[i64],
        now_ms: u64,
    ) -> (HistoryRoute, History) {
        if cois.is_empty() {
            return (HistoryRoute::Skipped, Ok(Vec::new()));
        }
        if let Some(ref ws_arc) = self.lighter_ws {
            let mut ws = ws_arc.lock().await;
            let _ = ws.drain_events(now_ms);
            if ws.is_ws_ready() {
                let rows = cois
                    .iter()
                    .filter_map(|&coi| ws.terminal_historical_order(coi))
                    .collect();
                return (HistoryRoute::Ws, Ok(rows));
            }
        }
        if let Err(err) = self.waf_breaker.ensure_rest_allowed() {
            return (HistoryRoute::RestBlocked, Err(err));
        }
        let result = lt
            .account_orders_by_client_ids(cois)
            .await
            .inspect_err(|err| {
                let _ = self.waf_breaker.observe_error(err, now_ms);
            });
        (HistoryRoute::Rest, result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal::Decimal;

    #[test]
    fn lighter_history_diagnostics_require_exact_scoped_terminals() {
        let order = HistoricalOrder {
            client_order_index: 17,
            owner_account_index: 5,
            market_index: 9,
            status: "filled".into(),
            transaction_time: 123,
            filled_base_amount: Decimal::ONE,
            filled_quote_amount: None,
        };
        let check = |route: HistoryRoute, rows: History| route.diagnostic(&rows, &[17], 5, 9);
        assert_eq!(
            check(HistoryRoute::Rest, Ok(vec![order.clone()])),
            "rest_complete"
        );
        assert_eq!(
            check(HistoryRoute::Ws, Ok(vec![order.clone()])),
            "ws_complete"
        );
        assert_eq!(
            check(
                HistoryRoute::Rest,
                Err(anyhow::anyhow!("synthetic private response"))
            ),
            "rest_error"
        );
        for rows in [
            vec![],
            vec![order.clone(), order.clone()],
            vec![HistoricalOrder {
                status: "open".into(),
                ..order.clone()
            }],
            vec![HistoricalOrder {
                market_index: 8,
                ..order.clone()
            }],
            vec![HistoricalOrder {
                owner_account_index: 4,
                ..order.clone()
            }],
            vec![HistoricalOrder {
                transaction_time: 0,
                ..order.clone()
            }],
            vec![HistoricalOrder {
                client_order_index: 18,
                ..order.clone()
            }],
        ] {
            assert_eq!(check(HistoryRoute::Rest, Ok(rows.clone())), "rest_gap");
            assert_eq!(check(HistoryRoute::Ws, Ok(rows)), "ws_gap");
        }
        let rows = Ok(vec![
            order.clone(),
            HistoricalOrder {
                client_order_index: 18,
                ..order
            },
        ]);
        assert_eq!(
            HistoryRoute::Rest.diagnostic(&rows, &[18, 17], 5, 9),
            "rest_complete"
        );
        assert_eq!(
            HistoryRoute::Rest.diagnostic(&rows, &[17, 17], 5, 9),
            "rest_gap"
        );
    }
}
