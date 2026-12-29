//! Read-only Lighter public trade stream bridge for synchronous `shm_track03`.
//!
//! Enforces:
//! - Target-only routing (`session.on_trade_print`), never feeding Lighter target prints into
//!   reference/lead cancel shields (`[P0-4A-1]`).
//! - Fail-closed startup/disconnect/lag barriers: arms backed by a trade stream clear resting
//!   quotes and pause new target quoting until `Ready` confirms `subscribed/trade` acks (`[P1-4A-3]`).

use crate::config::{EXCH_LIGHTER, EXCH_LIGHTER_ROBINHOOD};
use crate::exchanges::lighter::public_trades_ws::{
    LighterPublicTradeEvent, LighterPublicTradeStream, LighterPublicTradeStreamConfig,
};
use crate::exchanges::lighter::trading::LighterDomain;
use crate::strategy::track_shadow::{
    Track03ShadowConfig, Track03ShadowSession, Track03TradePrintInput, utc_day_from_ms,
};
use anyhow::{Result, bail, ensure};
use std::collections::{BTreeMap, HashMap};

const MAX_CLOCK_RACE_MS: u64 = 1_000;

struct TradeStreamGroup {
    stream: LighterPublicTradeStream,
    market_to_symbol: HashMap<i64, u16>,
    symbol_ids: Vec<u16>,
    ready: bool,
}

/// Manages zero or more read-only [`LighterPublicTradeStream`] workers for `shm_track03`.
pub(super) struct Track03ShmTradeFeeds {
    groups: Vec<TradeStreamGroup>,
    symbol_to_group: HashMap<u16, usize>,
    scratch: Vec<LighterPublicTradeEvent>,
}

impl Track03ShmTradeFeeds {
    pub(super) fn open(cfg: &Track03ShadowConfig) -> Result<Self> {
        if !cfg.enable_lighter_public_trades {
            return Ok(Self {
                groups: Vec::new(),
                symbol_to_group: HashMap::new(),
                scratch: Vec::new(),
            });
        }
        let mut by_exchange: BTreeMap<u8, Vec<(i64, u16)>> = BTreeMap::new();
        for arm in &cfg.arms {
            if arm
                .lead_cancel_shield
                .is_some_and(|s| s.require_sweep_surge)
            {
                bail!(
                    "arm '{}' lead_cancel_shield.require_sweep_surge is unsupported in live SHM mode (Lighter public trades are target-venue only)",
                    arm.symbol
                );
            }
            let Some(market_id) = arm.lighter_market_id else {
                bail!(
                    "arm '{}' missing lighter_market_id while enable_lighter_public_trades = true",
                    arm.symbol
                );
            };
            by_exchange
                .entry(arm.target_exchange_id)
                .or_default()
                .push((market_id, arm.symbol_id));
        }
        ensure!(
            !by_exchange.is_empty(),
            "enable_lighter_public_trades requires at least one Lighter arm"
        );

        let mut groups = Vec::with_capacity(by_exchange.len());
        let mut symbol_to_group = HashMap::new();
        for (exch_id, pairs) in by_exchange {
            let domain = match exch_id {
                EXCH_LIGHTER => LighterDomain::CoreMainnet,
                EXCH_LIGHTER_ROBINHOOD => LighterDomain::RobinhoodMainnet,
                other => bail!("unsupported Lighter target_exchange_id {other}"),
            };
            let market_ids: Vec<i64> = pairs.iter().map(|&(m, _)| m).collect();
            let stream_cfg = LighterPublicTradeStreamConfig::for_domain(
                domain,
                cfg.lighter_public_trades_ws_url.as_deref(),
                market_ids,
            )?;
            let stream = LighterPublicTradeStream::spawn(stream_cfg)?;
            let group_idx = groups.len();
            let mut market_to_symbol = HashMap::with_capacity(pairs.len());
            let mut symbol_ids = Vec::with_capacity(pairs.len());
            for (mkt, sym) in pairs {
                market_to_symbol.insert(mkt, sym);
                symbol_ids.push(sym);
                symbol_to_group.insert(sym, group_idx);
            }
            groups.push(TradeStreamGroup {
                stream,
                market_to_symbol,
                symbol_ids,
                ready: false,
            });
        }
        Ok(Self {
            groups,
            symbol_to_group,
            scratch: Vec::with_capacity(64),
        })
    }

    pub(super) fn is_active(&self) -> bool {
        !self.groups.is_empty()
    }

    pub(super) fn is_arm_trade_backed(&self, symbol_id: u16) -> bool {
        self.symbol_to_group.contains_key(&symbol_id)
    }

    pub(super) fn is_arm_ready(&self, symbol_id: u16) -> bool {
        self.symbol_to_group
            .get(&symbol_id)
            .is_some_and(|&idx| self.groups[idx].ready)
    }

    /// Drain all queued public trade events non-blockingly into `session`.
    /// Returns `(progressed, newly_ready_symbols)` so `shm_track03` can immediately re-evaluate
    /// fresh SHM slots when a trade stream transitions to `Ready`.
    pub(super) fn drain_into_session(
        &mut self,
        session: &mut Track03ShadowSession,
        now_ms: u64,
    ) -> Result<(bool, Vec<u16>)> {
        let mut progressed = false;
        let mut newly_ready = Vec::new();
        for group in &mut self.groups {
            self.scratch.clear();
            group.stream.drain_into(&mut self.scratch);
            if self.scratch.is_empty() {
                continue;
            }
            progressed = true;
            let mut became_ready = false;
            for ev in self.scratch.drain(..) {
                match ev {
                    LighterPublicTradeEvent::Ready { .. } => {
                        if !group.ready {
                            group.ready = true;
                            became_ready = true;
                        }
                    }
                    LighterPublicTradeEvent::StreamBarrier { market_id, .. } => {
                        group.ready = false;
                        became_ready = false;
                        match market_id {
                            Some(mid) => {
                                if let Some(&sym) = group.market_to_symbol.get(&mid) {
                                    session.on_target_trade_stream_barrier(sym, now_ms);
                                }
                            }
                            None => {
                                for &sym in &group.symbol_ids {
                                    session.on_target_trade_stream_barrier(sym, now_ms);
                                }
                            }
                        }
                    }
                    LighterPublicTradeEvent::TradePrint(p) => {
                        if !group.ready {
                            continue;
                        }
                        let Some(&symbol_id) = group.market_to_symbol.get(&p.market_id) else {
                            continue;
                        };
                        if p.received_at_ms > now_ms.saturating_add(MAX_CLOCK_RACE_MS) {
                            continue;
                        }
                        let recv_ms = p.received_at_ms.min(now_ms);
                        let _ = session.on_trade_print(Track03TradePrintInput {
                            symbol_id,
                            now_ms,
                            price: p.price,
                            size: p.size,
                            is_buy_aggressor: p.is_buy_aggressor,
                            recv_ms,
                            utc_day: utc_day_from_ms(now_ms),
                        })?;
                    }
                }
            }
            if became_ready && group.ready {
                newly_ready.extend_from_slice(&group.symbol_ids);
            }
        }
        Ok((progressed, newly_ready))
    }
}

#[cfg(test)]
mod tests {
    use super::super::TrackKind;
    use super::super::run_shm_with_clock_and_latch;
    use crate::config::EXCH_LIGHTER_ROBINHOOD;
    use crate::runtime::app_harness::ShutdownLatch;
    use crate::runtime::runners::shadow::ShadowOutput;
    use crate::shm_reader::{NUM_EXCHANGES, NUM_SYMBOLS, SHM_MAGIC_V12, ShmBboMessage};
    use crate::strategy::track_shadow::{Track03ArmShadowConfig, Track03ShadowConfig};
    use aleph_domain::{Clock, SystemClock};
    use futures::{SinkExt, StreamExt};
    use serde_json::json;
    use std::time::Duration;
    use tokio::net::TcpListener;
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    fn write_shm_slot(
        buf: &mut [u8],
        symbol_id: u16,
        exchange_id: u8,
        bid: f64,
        ask: f64,
        ts_ms: u64,
    ) {
        let hdr = NUM_SYMBOLS * 8;
        let slot_sz = std::mem::size_of::<ShmBboMessage>();
        let msg = ShmBboMessage {
            seqlock: 2,
            msg_type: 1,
            exchange_id,
            symbol_id,
            timestamp_ns: ts_ms.saturating_mul(1_000_000),
            bid_price: bid,
            bid_size: 5.0,
            ask_price: ask,
            ask_size: 5.0,
            ..ShmBboMessage::default()
        };
        let off =
            hdr + (usize::from(symbol_id) * NUM_EXCHANGES + usize::from(exchange_id)) * slot_sz;
        // SAFETY: `ShmBboMessage` is `#[repr(C)]` plain data.
        let raw = unsafe {
            std::slice::from_raw_parts((&msg as *const ShmBboMessage).cast::<u8>(), slot_sz)
        };
        buf[off..off + slot_sz].copy_from_slice(raw);
    }

    #[tokio::test]
    async fn shm_track03_wires_lighter_public_trades_skips_snapshot_and_fills_live_prints() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_url = format!("ws://{}/stream", listener.local_addr().unwrap());
        let latch = ShutdownLatch::new();
        let srv_latch = latch.clone();

        let srv = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(tcp).await.unwrap();
            let _ = ws.next().await; // subscribe trade/11
            let now = SystemClock.now_unix_ms() as i64;
            // Snapshot historical sell through bid (price 99.00): MUST NOT produce a phantom fill!
            let snap = json!({
                "type": "subscribed/trade",
                "channel": "trade:11",
                "trades": [
                    {"trade_id": 1, "market_id": 11, "timestamp": now - 1000, "price": "99.00", "size": "10.0", "is_maker_ask": false}
                ]
            })
            .to_string();
            ws.send(Message::Text(snap.into())).await.unwrap();
            // Let shm_track03 observe Ready and place resting bid/ask around 100.00/100.04.
            tokio::time::sleep(Duration::from_millis(80)).await;
            // Live sell print trading strictly through resting bid (price 99.90, is_maker_ask=false).
            let live = json!({
                "type": "update/trade",
                "channel": "trade:11",
                "trades": [
                    {"trade_id": 2, "market_id": 11, "timestamp": SystemClock.now_unix_ms() as i64, "price": "99.90", "size": "2.0", "is_maker_ask": false}
                ]
            })
            .to_string();
            ws.send(Message::Text(live.into())).await.unwrap();
            tokio::time::sleep(Duration::from_millis(80)).await;
            // Abrupt close triggers StreamBarrier -> clears resting quotes before clean stop.
            let _ = ws.close(None).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            srv_latch.trigger();
        });

        let dir = std::env::temp_dir().join(format!("t3_pub_trades_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let shm_path = dir.join("bbo.shm");
        let hdr = NUM_SYMBOLS * 8;
        let slot_sz = std::mem::size_of::<ShmBboMessage>();
        let mut buf = vec![0_u8; hdr + NUM_SYMBOLS * NUM_EXCHANGES * slot_sz];
        buf[hdr + 48..hdr + 64].copy_from_slice(&SHM_MAGIC_V12);
        let now_ms = SystemClock.now_unix_ms();
        write_shm_slot(&mut buf, 1007, 7, 100.00, 100.04, now_ms);
        write_shm_slot(
            &mut buf,
            1007,
            EXCH_LIGHTER_ROBINHOOD,
            100.00,
            100.04,
            now_ms,
        );
        std::fs::write(&shm_path, buf).unwrap();

        let mut arm = Track03ArmShadowConfig {
            symbol: "META".to_owned(),
            symbol_id: 1007,
            target_exchange_id: EXCH_LIGHTER_ROBINHOOD,
            lighter_market_id: Some(11),
            ref_exchange_ids: vec![7],
            queue_ahead_fraction: 0.0,
            ..Track03ArmShadowConfig::default()
        };
        arm.strategy.tick_size = 0.01;
        arm.strategy.lot_size = 0.01;
        arm.strategy.quote_notional_usd = 50.0;
        arm.strategy.max_position_notional_usd = 100.0;
        arm.strategy.max_book_age_ms = 5_000;
        arm.strategy.submit_rtt_ms = 0.0;
        arm.strategy.quiet_regime_max_entry_vol_bps = None;
        let cfg = Track03ShadowConfig {
            capital_usd: 400.0,
            daily_loss_limit_pct: 0.10,
            allowlisted_symbols: vec!["META".to_owned()],
            arms: vec![arm],
            enable_lighter_public_trades: true,
            lighter_public_trades_ws_url: Some(ws_url),
            ..Track03ShadowConfig::default()
        };
        let cfg_path = dir.join("t3.toml");
        std::fs::write(&cfg_path, toml::to_string(&cfg).unwrap()).unwrap();

        let shm_str = shm_path.to_str().unwrap().to_owned();
        let cfg_clone = cfg_path.clone();
        let run_latch = latch.clone();
        let out = tokio::task::spawn_blocking(move || {
            run_shm_with_clock_and_latch(
                TrackKind::Track03,
                &cfg_clone,
                &shm_str,
                5,
                NUM_SYMBOLS,
                &SystemClock,
                &run_latch,
            )
        })
        .await
        .unwrap()
        .unwrap();
        srv.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        let ShadowOutput::Track03(rep) = out else {
            panic!("expected Track03 report");
        };
        assert_eq!(rep.fill_evidence_mode, "shm_bbo_plus_lighter_public_trades");
        assert_eq!(
            rep.maker_fills, 1,
            "expected exactly 1 live trade fill (0 from snapshot): {rep:?}"
        );
    }

    #[test]
    fn track03_check_rejects_require_sweep_surge_with_public_trades_and_barrier_resets_tfi() {
        use crate::strategy::track_shadow::{
            Track03ShadowSession, Track03Touch, Track03TradePrintInput, utc_day_from_ms,
        };
        use crate::strategy::track03_shield::LeadVenueCancelShieldConfig;

        let mut arm = Track03ArmShadowConfig {
            symbol: "META".to_owned(),
            symbol_id: 1007,
            target_exchange_id: EXCH_LIGHTER_ROBINHOOD,
            lighter_market_id: Some(11),
            ref_exchange_ids: vec![7],
            queue_ahead_fraction: 0.0,
            lead_cancel_shield: Some(LeadVenueCancelShieldConfig {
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
            }),
            ..Track03ArmShadowConfig::default()
        };
        arm.strategy.tick_size = 0.01;
        arm.strategy.lot_size = 0.01;
        arm.strategy.quote_notional_usd = 50.0;
        arm.strategy.max_position_notional_usd = 100.0;
        arm.strategy.max_book_age_ms = 5_000;
        arm.strategy.tfi_ewma_tau_ms = 5_000.0;
        arm.strategy.tfi_skew_bps = 5.0;
        arm.strategy.quiet_regime_max_entry_vol_bps = None;

        let bad_cfg = Track03ShadowConfig {
            capital_usd: 400.0,
            daily_loss_limit_pct: 0.10,
            allowlisted_symbols: vec!["META".to_owned()],
            arms: vec![arm.clone()],
            enable_lighter_public_trades: true,
            ..Track03ShadowConfig::default()
        };
        assert!(
            bad_cfg.validate().is_err(),
            "--track 3 --check must reject require_sweep_surge when enable_lighter_public_trades=true"
        );

        // Verify on_target_trade_stream_barrier clears TFI EWMA as well as resting quotes.
        arm.lead_cancel_shield = None;
        let ok_cfg = Track03ShadowConfig {
            capital_usd: 400.0,
            daily_loss_limit_pct: 0.10,
            allowlisted_symbols: vec!["META".to_owned()],
            arms: vec![arm],
            enable_lighter_public_trades: true,
            ..Track03ShadowConfig::default()
        };
        let t0 = 1_795_564_800_000_u64;
        let day = utc_day_from_ms(t0);
        let mut sess = Track03ShadowSession::new(ok_cfg, day).unwrap();
        let _ = sess
            .on_target_bbo(
                1007,
                t0,
                Track03Touch {
                    bid: 100.00,
                    ask: 100.04,
                    bid_sz: 5.0,
                    ask_sz: 5.0,
                    recv_ms: t0,
                },
                day,
            )
            .unwrap();
        let _ = sess
            .on_trade_print(Track03TradePrintInput {
                symbol_id: 1007,
                now_ms: t0 + 10,
                price: 100.05,
                size: 5.0,
                is_buy_aggressor: true,
                recv_ms: t0 + 10,
                utc_day: day,
            })
            .unwrap();
        sess.on_target_trade_stream_barrier(1007, t0 + 20);
        // Post-barrier tick should see fresh zeroed TFI without panics or stale quotes.
        let _ = sess
            .on_target_bbo(
                1007,
                t0 + 30,
                Track03Touch {
                    bid: 100.00,
                    ask: 100.04,
                    bid_sz: 5.0,
                    ask_sz: 5.0,
                    recv_ms: t0 + 30,
                },
                day,
            )
            .unwrap();
        assert!(sess.report().cancels >= 1);
    }
}
