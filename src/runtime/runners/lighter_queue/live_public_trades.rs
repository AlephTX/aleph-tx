//! Optional read-only [`LighterPublicTradeStream`] feed adapter for `lighter_queue_mm`.

use super::super::config::LighterQueueMmConfig;
use super::super::oms::{LighterQueueOms, OmsCommand, TargetBookPoll};
use super::super::resolve_lighter_domain;
use crate::exchanges::lighter::public_trades_ws::{
    LighterPublicTradeEvent, LighterPublicTradeStream, LighterPublicTradeStreamConfig,
};
use anyhow::Result;

/// Non-blocking public trade feed driving target-only TFI & fail-closed barriers in `lighter_queue`.
pub(super) struct LighterQueuePublicTradeFeed {
    stream: Option<LighterPublicTradeStream>,
    market_id: i64,
    ready: bool,
    scratch: Vec<LighterPublicTradeEvent>,
}

impl LighterQueuePublicTradeFeed {
    pub(super) fn open(cfg: &LighterQueueMmConfig) -> Result<Self> {
        if !cfg.use_public_trade_stream {
            return Ok(Self {
                stream: None,
                market_id: cfg.arm.market_id,
                ready: false,
                scratch: Vec::new(),
            });
        }
        let domain = resolve_lighter_domain(&cfg.network, &cfg.lighter_domain)?;
        let stream_cfg = LighterPublicTradeStreamConfig::for_domain(
            domain,
            cfg.public_trades_ws_url.as_deref(),
            vec![cfg.arm.market_id],
        )?;
        let stream = LighterPublicTradeStream::spawn(stream_cfg)?;
        Ok(Self {
            stream: Some(stream),
            market_id: cfg.arm.market_id,
            ready: false,
            scratch: Vec::with_capacity(64),
        })
    }

    pub(super) fn blocks_new_entries(&self) -> bool {
        self.stream.is_some() && !self.ready
    }

    pub(super) fn drain_into_oms(
        &mut self,
        oms: &mut LighterQueueOms,
        target_poll: &TargetBookPoll,
        now_ms: u64,
    ) -> Vec<OmsCommand> {
        let Some(ref stream) = self.stream else {
            return Vec::new();
        };
        self.scratch.clear();
        stream.drain_into(&mut self.scratch);
        let mut cmds = Vec::new();
        for ev in self.scratch.drain(..) {
            match ev {
                LighterPublicTradeEvent::Ready { .. } => {
                    self.ready = true;
                }
                LighterPublicTradeEvent::StreamBarrier { .. } => {
                    self.ready = false;
                    cmds.extend(oms.on_target_trade_stream_barrier(now_ms));
                }
                LighterPublicTradeEvent::TradePrint(p) => {
                    if self.ready && p.market_id == self.market_id {
                        let _ = oms.on_target_trade_print(
                            p.price,
                            p.size,
                            p.is_buy_aggressor,
                            p.received_at_ms,
                            now_ms,
                            target_poll,
                        );
                    }
                }
            }
        }
        cmds
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::EXCH_LIGHTER_ROBINHOOD;
    use crate::runtime::runners::lighter_queue::preflight::verify_contract_meta;
    use crate::runtime::runners::lighter_queue::venue::LighterContractMeta;
    use crate::strategy::queue_priority_mm::{QuoteSide, VenueBookUpdate};
    use crate::strategy::track03_shield::LeadVenueCancelShieldConfig;
    use aleph_domain::{Clock, SystemClock};
    use futures::{SinkExt, StreamExt};
    use serde_json::json;
    use std::time::Duration;
    use tokio::net::TcpListener;
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    fn sample_cfg(ws_url: Option<String>) -> LighterQueueMmConfig {
        let mut strat = crate::strategy::queue_priority_mm::QueuePriorityMmConfig {
            tick_size: 0.01,
            lot_size: 0.01,
            min_notional_usd: 5.0,
            quote_notional_usd: 20.0,
            max_position_notional_usd: 60.0,
            max_book_age_ms: 5_000,
            tfi_ewma_tau_ms: 5_000.0,
            tfi_skew_bps: 5.0,
            ..Default::default()
        };
        strat.quiet_regime_max_entry_vol_bps = None;
        serde_json::from_value(json!({
            "network": "mainnet",
            "lighter_domain": "robinhood",
            "use_public_trade_stream": ws_url.is_some(),
            "public_trades_ws_url": ws_url,
            "arm": {
                "symbol": "META",
                "symbol_id": 1007,
                "market_id": 11,
                "target_exchange_id": EXCH_LIGHTER_ROBINHOOD,
                "ref_exchange_ids": [7],
                "price_decimals": 2,
                "size_decimals": 2,
                "min_base_amount": 0.01,
                "min_quote_amount": 5.0,
                "strategy": strat
            }
        }))
        .unwrap()
    }

    #[test]
    fn preflight_and_config_reject_require_sweep_surge_even_with_public_trade_stream() {
        let mut cfg = sample_cfg(Some("ws://127.0.0.1:9000/stream".to_owned()));
        cfg.arm.lead_cancel_shield = Some(LeadVenueCancelShieldConfig {
            adverse_move_bps: 1.5,
            min_ref_mid: 1e-6,
            require_exceed_target_half_spread: false,
            half_spread_mult: 1.0,
            require_sweep_surge: true,
            sweep_burst_window_ms: 250,
            min_sweep_burst_notional_usd: 500.0,
            min_sweep_burst_prints: 1,
            anchor_window_ms: 250,
            require_lead_book_collapse: false,
            lead_l1_collapse_ratio: 0.4,
        });
        assert!(cfg.validate().is_err());
        let meta = LighterContractMeta {
            market_id: 11,
            symbol: "META".to_owned(),
            market_type: "perp".to_owned(),
            status: "active".to_owned(),
            price_decimals: 2,
            size_decimals: 2,
            min_base_amount: Some("0.01".to_owned()),
            min_quote_amount: Some("5.0".to_owned()),
            default_initial_margin_fraction: Some(5000),
            maintenance_margin_fraction: Some(2500),
            last_trade_price: Some(100.0),
        };
        assert!(verify_contract_meta(&cfg, &meta).is_err());
    }

    #[tokio::test]
    async fn public_trade_feed_drives_target_tfi_and_barriers_cancel_only_opening_quotes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/stream", listener.local_addr().unwrap());

        let srv = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(tcp).await.unwrap();
            let _ = ws.next().await;
            let now = SystemClock.now_unix_ms() as i64;
            let snap = json!({
                "type": "subscribed/trade",
                "channel": "trade:11",
                "trades": [{"trade_id": 10, "market_id": 11, "timestamp": now - 500, "price": "100.0", "size": "50.0", "is_maker_ask": true}]
            })
            .to_string();
            ws.send(Message::Text(snap.into())).await.unwrap();
            tokio::time::sleep(Duration::from_millis(40)).await;
            let live = json!({
                "type": "update/trade",
                "channel": "trade:11",
                "trades": [{"trade_id": 11, "market_id": 11, "timestamp": SystemClock.now_unix_ms() as i64, "price": "100.05", "size": "5.0", "is_maker_ask": true}]
            })
            .to_string();
            ws.send(Message::Text(live.into())).await.unwrap();
            tokio::time::sleep(Duration::from_millis(60)).await;
            let _ = ws.close(None).await;
        });

        let cfg = sample_cfg(Some(url));
        cfg.validate().unwrap();
        let mut oms = LighterQueueOms::new(
            cfg.arm.clone(),
            cfg.max_price_band_bps,
            cfg.max_venue_clock_skew_ms,
            cfg.defense,
        )
        .unwrap();
        let mut feed = LighterQueuePublicTradeFeed::open(&cfg).unwrap();
        assert!(feed.blocks_new_entries());

        let now0 = SystemClock.now_unix_ms();
        let book = VenueBookUpdate {
            bids: vec![(100.00, 10.0)],
            asks: vec![(100.04, 10.0)],
            received_at_ms: now0,
            source_ms: Some(now0),
        };
        // Seed one opening bid (reduce_only=false) and one reduce-only exit ask (reduce_only=true).
        oms.record_place_pending(QuoteSide::Bid, 101, 100.00, 0.2, false, false, now0)
            .unwrap();
        oms.on_order_resting(101, Some(1001));
        oms.record_place_pending(QuoteSide::Ask, 102, 100.04, 0.2, true, false, now0)
            .unwrap();
        oms.on_order_resting(102, Some(1002));

        let mut saw_print = false;
        let mut barrier_cmds = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            let now = SystemClock.now_unix_ms();
            let live_book = VenueBookUpdate {
                received_at_ms: now,
                source_ms: Some(now),
                ..book.clone()
            };
            let poll = TargetBookPoll::Valid(live_book.clone());
            let cmds = feed.drain_into_oms(&mut oms, &poll, now);
            if !saw_print && oms.counters.public_trade_prints == 1 {
                saw_print = true;
                assert!(!feed.blocks_new_entries());
                assert_eq!(oms.counters.shield_cancels, 0);
                let _ = oms.evaluate_tick(
                    TargetBookPoll::Valid(live_book),
                    now,
                    false,
                    0.0,
                    false,
                    false,
                );
                assert!(oms.engine().telemetry().tfi_norm > 0.0);
            }
            if !cmds.is_empty() {
                barrier_cmds = cmds;
                let _ = oms.evaluate_tick(
                    TargetBookPoll::Valid(VenueBookUpdate {
                        received_at_ms: now,
                        source_ms: Some(now),
                        ..book.clone()
                    }),
                    now,
                    true,
                    0.0,
                    false,
                    false,
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(saw_print, "expected live public trade print to update TFI");
        assert!(
            feed.blocks_new_entries(),
            "disconnect must re-block new entries"
        );
        assert_eq!(oms.counters.public_trade_barriers, 1);
        assert_eq!(
            oms.engine().telemetry().tfi_norm,
            0.0,
            "barrier must reset TFI"
        );
        assert_eq!(
            barrier_cmds.len(),
            1,
            "only opening quote canceled, not reduce_only exit"
        );
        assert!(matches!(
            barrier_cmds[0],
            OmsCommand::CancelOrder {
                coi: 101,
                side: QuoteSide::Bid,
                reason: "public_trade_stream_barrier",
                ..
            }
        ));

        drop(feed);
        srv.await.unwrap();
    }

    #[test]
    fn stale_or_crossed_target_book_never_arms_false_sweep_cooldown() {
        let mut cfg = sample_cfg(None);
        cfg.arm.strategy.require_fresh_reference = false;
        cfg.arm.strategy.sweep_cooldown_ms = 5_000;
        cfg.arm.strategy.sweep_print_pull_ratio = 0.5;
        cfg.arm.strategy.sweep_min_notional_usd = 10.0;
        cfg.arm.strategy.tfi_skew_bps = 0.0;
        let mut oms = LighterQueueOms::new(
            cfg.arm.clone(),
            cfg.max_price_band_bps,
            cfg.max_venue_clock_skew_ms,
            cfg.defense,
        )
        .unwrap();
        let t0 = 1_800_000_000_000_u64;
        // Seed last_target_book at t0 with ask=100.04.
        let book0 = VenueBookUpdate {
            bids: vec![(100.00, 10.0)],
            asks: vec![(100.04, 10.0)],
            received_at_ms: t0,
            source_ms: Some(t0),
        };
        let _ = oms.evaluate_tick(TargetBookPoll::Valid(book0), t0, false, 0.0, false, false);
        // 1. On InvalidOrCrossed poll, a trade through 100.04 (100.50) must NOT use cached
        //    last_target_book to arm ask_sweep_until_ms.
        assert!(oms.on_target_trade_print(
            100.50,
            5.0,
            true,
            t0 + 50,
            t0 + 50,
            &TargetBookPoll::InvalidOrCrossed,
        ));
        // 2. On stale Valid(b) poll (age 6_100ms > max_book_age_ms 5_000ms), trade through 100.04
        //    must also NOT arm ask_sweep_until_ms.
        let stale_book = VenueBookUpdate {
            bids: vec![(100.00, 10.0)],
            asks: vec![(100.04, 10.0)],
            received_at_ms: t0 - 6_000,
            source_ms: Some(t0 - 6_000),
        };
        assert!(oms.on_target_trade_print(
            100.50,
            5.0,
            true,
            t0 + 100,
            t0 + 100,
            &TargetBookPoll::Valid(stale_book),
        ));
        // Verify engine still quotes the ask cleanly at t0 + 150 (ask_sweep_until_ms == 0).
        let fresh1 = VenueBookUpdate {
            bids: vec![(100.00, 10.0)],
            asks: vec![(100.04, 10.0)],
            received_at_ms: t0 + 150,
            source_ms: Some(t0 + 150),
        };
        let cmds_no_sweep = oms.evaluate_tick(
            TargetBookPoll::Valid(fresh1.clone()),
            t0 + 150,
            false,
            0.0,
            false,
            false,
        );
        assert!(
            cmds_no_sweep.iter().any(|c| matches!(
                c,
                OmsCommand::PlaceAlo {
                    side: QuoteSide::Ask,
                    ..
                }
            )),
            "stale/crossed polls must not arm false ask sweep cooldown: {cmds_no_sweep:?}"
        );
        // 3. Positive control: the exact same print against a FRESH Valid target book DOES arm
        //    ask_sweep_until_ms and suppresses Ask quoting on the next tick.
        assert!(oms.on_target_trade_print(
            100.50,
            5.0,
            true,
            t0 + 200,
            t0 + 200,
            &TargetBookPoll::Valid(fresh1),
        ));
        let fresh2 = VenueBookUpdate {
            bids: vec![(100.00, 10.0)],
            asks: vec![(100.04, 10.0)],
            received_at_ms: t0 + 250,
            source_ms: Some(t0 + 250),
        };
        let cmds_swept = oms.evaluate_tick(
            TargetBookPoll::Valid(fresh2),
            t0 + 250,
            false,
            0.0,
            false,
            false,
        );
        assert!(
            !cmds_swept.iter().any(|c| matches!(
                c,
                OmsCommand::PlaceAlo {
                    side: QuoteSide::Ask,
                    ..
                }
            )),
            "fresh valid target book must arm ask sweep cooldown: {cmds_swept:?}"
        );
    }
}
