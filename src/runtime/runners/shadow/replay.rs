use super::{ReplayEvent, ShadowOutput, TrackKind, load_toml};
use crate::strategy::track_shadow::{
    LeadLagTouch, MakerTouch, Track01BboConfirmInput, Track01ShadowConfig, Track01ShadowSession,
    Track02MakerTradePrintInput, Track02ShadowConfig, Track02ShadowSession, Track03RefPrintInput,
    Track03ShadowConfig, Track03ShadowSession, Track03Touch, Track03TradePrintInput,
    utc_day_from_ms,
};
use aleph_domain::Clock;
use anyhow::{Context, Result, bail};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;

fn parse_line(
    line_idx: usize,
    line: std::io::Result<String>,
    previous_dispatch: &mut Option<u64>,
) -> Result<Option<ReplayEvent>> {
    let line_number = line_idx + 1;
    let line = line.with_context(|| format!("read line {line_number}"))?;
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let ev: ReplayEvent = serde_json::from_str(trimmed)
        .with_context(|| format!("parse event at line {line_number}"))?;
    let now_ms = ev.dispatch_ms();
    if let ReplayEvent::Track3Print {
        recv_ms,
        venue_clock: Some(clock),
        ..
    } = &ev
    {
        clock
            .aligned_ms(*recv_ms, now_ms)
            .with_context(|| format!("invalid track3_print clock at line {line_number}"))?;
    }
    if previous_dispatch.is_some_and(|previous| now_ms < previous) {
        bail!("replay dispatch time regressed at line {line_number}");
    }
    *previous_dispatch = Some(now_ms);
    Ok(Some(ev))
}

fn replay_events(reader: impl BufRead) -> impl Iterator<Item = Result<ReplayEvent>> {
    let mut previous = None;
    reader
        .lines()
        .enumerate()
        .filter_map(move |(idx, line)| parse_line(idx, line, &mut previous).transpose())
}

#[cfg(test)]
fn parse_replay_events(reader: impl BufRead) -> Result<Vec<ReplayEvent>> {
    replay_events(reader).collect()
}

type ReplayStream<'a> = Box<dyn Iterator<Item = Result<ReplayEvent>> + 'a>;

fn open_replay<'a>(
    path: &'a Path,
    persistent: bool,
    clock: &impl Clock,
) -> Result<(i32, ReplayStream<'a>)> {
    let file = fs::File::open(path).with_context(|| format!("open replay {}", path.display()))?;
    let mut events = replay_events(BufReader::new(file))
        .map(move |row| row.with_context(|| format!("read replay {}", path.display())));
    let first = events.next().transpose()?;
    let init_day = first.as_ref().map_or_else(
        || utc_day_from_ms(clock.now_unix_ms()),
        ReplayEvent::initial_utc_day,
    );
    let events = first.into_iter().map(Ok).chain(events);
    // Ledger and daily-loss writes must never precede a late parse/clock failure.
    let events: ReplayStream<'_> = if persistent {
        Box::new(events.collect::<Result<Vec<_>>>()?.into_iter().map(Ok))
    } else {
        Box::new(events)
    };
    Ok((init_day, events))
}

/// Run deterministic JSONL replay for Track 01, 02, or 03 using `clock` for fallback UTC day.
pub fn run_replay<C: Clock>(
    track: TrackKind,
    config_path: &Path,
    replay_path: &Path,
    clock: &C,
) -> Result<ShadowOutput> {
    run_replay_with_ledger(track, config_path, replay_path, clock, None)
}

/// Same as [`run_replay`], optionally writing Track 01 per-intent attribution events to `ledger_out`.
pub fn run_replay_with_ledger<C: Clock>(
    track: TrackKind,
    config_path: &Path,
    replay_path: &Path,
    clock: &C,
    ledger_out: Option<&Path>,
) -> Result<ShadowOutput> {
    if ledger_out.is_some() && !matches!(track, TrackKind::Track01) {
        bail!("--ledger-out is only supported for Track 01");
    }
    let open = |persist| open_replay(replay_path, persist, clock);
    match track {
        TrackKind::Track01 => {
            let cfg: Track01ShadowConfig = load_toml(config_path)?;
            let (day, events) = open(cfg.daily_loss_state_path.is_some() || ledger_out.is_some())?;
            replay_track01(cfg, events, day, ledger_out)
        }
        TrackKind::Track02 => {
            let cfg: Track02ShadowConfig = load_toml(config_path)?;
            let (day, events) = open(cfg.daily_loss_state_path.is_some())?;
            replay_track02(cfg, events, day)
        }
        TrackKind::Track03 => {
            let cfg: Track03ShadowConfig = load_toml(config_path)?;
            let (day, events) = open(cfg.daily_loss_state_path.is_some())?;
            replay_track03(cfg, events, day)
        }
    }
}

fn replay_track01(
    cfg: Track01ShadowConfig,
    events: ReplayStream<'_>,
    init_day: i32,
    ledger_out: Option<&Path>,
) -> Result<ShadowOutput> {
    let mut session = Track01ShadowSession::new(cfg, init_day)?;
    if let Some(path) = ledger_out {
        session.attach_ledger(path)?;
    }
    for (tape_event_index, ev) in events.enumerate() {
        let ReplayEvent::Track1Bbo {
            symbol_id,
            now_ms,
            ref_bid,
            ref_ask,
            ref_recv_ms,
            confirm_bid,
            confirm_ask,
            confirm_recv_ms,
            tgt_bid,
            tgt_ask,
            tgt_recv_ms,
            tgt_bid_sz,
            tgt_ask_sz,
            utc_day,
        } = ev?
        else {
            bail!("Track 01 replay encountered non-Track1Bbo event");
        };
        let day = utc_day.unwrap_or_else(|| utc_day_from_ms(now_ms));
        let confirm_touch = match (confirm_bid, confirm_ask, confirm_recv_ms) {
            (Some(bid), Some(ask), Some(recv_ms)) => Some(LeadLagTouch { bid, ask, recv_ms }),
            _ => None,
        };
        session.set_tape_event_index(tape_event_index);
        let _ = session.on_bbo_pair_with_confirm(Track01BboConfirmInput {
            symbol_id,
            now_ms,
            ref_touch: LeadLagTouch {
                bid: ref_bid,
                ask: ref_ask,
                recv_ms: ref_recv_ms,
            },
            confirm_touch,
            tgt_touch: LeadLagTouch {
                bid: tgt_bid,
                ask: tgt_ask,
                recv_ms: tgt_recv_ms,
            },
            tgt_bid_sz,
            tgt_ask_sz,
            utc_day: day,
        })?;
    }
    session.flush_ledger()?;
    Ok(ShadowOutput::Track01(session.report()))
}

fn replay_track02(
    cfg: Track02ShadowConfig,
    events: ReplayStream<'_>,
    init_day: i32,
) -> Result<ShadowOutput> {
    let mut session = Track02ShadowSession::new(cfg, init_day)?;
    for ev in events {
        match ev? {
            ReplayEvent::Track2Ref {
                symbol_id,
                now_ms,
                ref_mid,
            } => {
                session.on_reference_mid(symbol_id, now_ms, ref_mid);
            }
            ReplayEvent::Track2Pair {
                symbol_id,
                now_ms,
                maker_bid,
                maker_ask,
                maker_recv_ms,
                hedge_bid,
                hedge_ask,
                hedge_recv_ms,
                hedge_bid_sz,
                hedge_ask_sz,
                utc_day,
            } => {
                let day = utc_day.unwrap_or_else(|| utc_day_from_ms(now_ms));
                let hedge_l1 = hedge_bid_sz.zip(hedge_ask_sz);
                let _ = session.on_pair_books_with_l1(
                    symbol_id,
                    now_ms,
                    MakerTouch {
                        bid: maker_bid,
                        ask: maker_ask,
                        recv_ms: maker_recv_ms,
                    },
                    MakerTouch {
                        bid: hedge_bid,
                        ask: hedge_ask,
                        recv_ms: hedge_recv_ms,
                    },
                    hedge_l1,
                    day,
                )?;
            }
            ReplayEvent::Track2Print {
                symbol_id,
                now_ms,
                trade_px,
                trade_sz,
                is_buy_aggressor,
                hedge_bid,
                hedge_ask,
                hedge_recv_ms,
                utc_day,
            } => {
                let day = utc_day.unwrap_or_else(|| utc_day_from_ms(now_ms));
                let _ = session.on_maker_trade_print(Track02MakerTradePrintInput {
                    symbol_id,
                    now_ms,
                    trade_px,
                    trade_sz,
                    is_buy_aggressor,
                    hedge: MakerTouch {
                        bid: hedge_bid,
                        ask: hedge_ask,
                        recv_ms: hedge_recv_ms,
                    },
                    utc_day: day,
                })?;
            }
            _ => {
                bail!("Track 02 replay encountered non-Track2 event");
            }
        }
    }
    Ok(ShadowOutput::Track02(session.report()))
}

fn dispatch_track03_event(session: &mut Track03ShadowSession, ev: ReplayEvent) -> Result<()> {
    match ev {
        ReplayEvent::Track3Ref {
            symbol_id,
            exchange_id,
            now_ms,
            bid,
            ask,
            bid_sz,
            ask_sz,
            recv_ms,
        } => {
            let requires_depth = session.config().arms.iter().any(|a| {
                a.symbol_id == symbol_id
                    && a.lead_cancel_shield
                        .is_some_and(|s| s.require_lead_book_collapse)
            });
            if requires_depth && (bid_sz.is_none() || ask_sz.is_none()) {
                bail!(
                    "Track3Ref for symbol_id={symbol_id} exchange_id={exchange_id} at now_ms={now_ms} missing bid_sz/ask_sz while require_lead_book_collapse is enabled"
                );
            }
            let _ = session.on_reference_touch(
                symbol_id,
                exchange_id,
                now_ms,
                Track03Touch {
                    bid,
                    ask,
                    bid_sz: bid_sz.unwrap_or(1.0),
                    ask_sz: ask_sz.unwrap_or(1.0),
                    recv_ms: recv_ms.unwrap_or(now_ms),
                },
            );
        }
        ReplayEvent::Track3Bbo {
            symbol_id,
            now_ms,
            bid,
            ask,
            bid_sz,
            ask_sz,
            recv_ms,
            bids,
            asks,
            utc_day,
        } => {
            let day = utc_day.unwrap_or_else(|| utc_day_from_ms(now_ms));
            match (bids.as_deref(), asks.as_deref()) {
                (Some(b_lvls), Some(a_lvls)) => {
                    let _ = session
                        .on_target_l2_bbo(symbol_id, now_ms, b_lvls, a_lvls, recv_ms, day)?;
                }
                _ => {
                    let _ = session.on_target_bbo(
                        symbol_id,
                        now_ms,
                        Track03Touch {
                            bid,
                            ask,
                            bid_sz,
                            ask_sz,
                            recv_ms,
                        },
                        day,
                    )?;
                }
            }
        }
        ReplayEvent::Track3Print {
            symbol_id,
            now_ms,
            price,
            size,
            is_buy_aggressor,
            recv_ms,
            venue_clock,
            utc_day,
            exchange_id,
        } => {
            let arm_cfg = session
                .config()
                .arms
                .iter()
                .find(|a| a.symbol_id == symbol_id);
            let route_target = match exchange_id {
                Some(exch_id) if arm_cfg.is_some_and(|a| a.ref_exchange_ids.contains(&exch_id)) => {
                    let _ = session.on_reference_trade_print_with_recv(Track03RefPrintInput {
                        symbol_id,
                        exchange_id: exch_id,
                        now_ms,
                        recv_ms: recv_ms.unwrap_or(now_ms),
                        price,
                        size,
                        is_buy_aggressor,
                    });
                    false
                }
                Some(exch_id) => arm_cfg.is_some_and(|a| a.target_exchange_id == exch_id),
                None => true,
            };
            if route_target {
                let day = utc_day.unwrap_or_else(|| utc_day_from_ms(now_ms));
                let input = Track03TradePrintInput {
                    symbol_id,
                    now_ms,
                    price,
                    size,
                    is_buy_aggressor,
                    recv_ms: recv_ms.unwrap_or(now_ms),
                    utc_day: day,
                };
                if let Some(clock) = venue_clock {
                    session
                        .on_trade_print_at_venue_time(input, clock.aligned_ms(recv_ms, now_ms)?)?;
                } else {
                    session.on_trade_print(input)?;
                }
            }
        }
        ReplayEvent::Track3Barrier {
            symbol_id,
            now_ms,
            exchange_id,
            reason: _,
        } => {
            let arm_cfg = session
                .config()
                .arms
                .iter()
                .find(|a| a.symbol_id == symbol_id);
            match exchange_id {
                None => {
                    session.clear_arm_quotes(symbol_id, now_ms);
                    session.retire_reference_barrier(symbol_id, None);
                }
                Some(exch_id) if arm_cfg.is_some_and(|a| a.target_exchange_id == exch_id) => {
                    session.clear_arm_quotes(symbol_id, now_ms);
                }
                Some(exch_id) if arm_cfg.is_some_and(|a| a.ref_exchange_ids.contains(&exch_id)) => {
                    session.record_venue_crossed_drop(symbol_id, exch_id);
                    session.retire_reference_barrier(symbol_id, Some(exch_id));
                }
                Some(_) => {}
            }
        }
        _ => {
            bail!("Track 03 replay encountered non-Track3 event");
        }
    }
    Ok(())
}

fn replay_track03(
    cfg: Track03ShadowConfig,
    events: ReplayStream<'_>,
    init_day: i32,
) -> Result<ShadowOutput> {
    let mut session = Track03ShadowSession::new(cfg, init_day)?;
    for ev in events {
        dispatch_track03_event(&mut session, ev?)?;
    }
    Ok(ShadowOutput::Track03(session.report()))
}

#[cfg(test)]
#[path = "replay_track03_clock_tests.rs"]
mod track03_clock_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategy::queue_priority_mm::QueuePriorityMmConfig;
    use crate::strategy::track_shadow::{Track03ArmShadowConfig, UtcSession};
    use crate::strategy::track03_shield::LeadVenueCancelShieldConfig;

    #[test]
    fn tape_dispatch_time_is_monotonic_across_markets_but_receipts_may_arrive_late() {
        let first = r#"{"kind":"track3_ref","symbol_id":1,"exchange_id":7,"now_ms":100,"recv_ms":99,"bid":10,"ask":11}"#;
        let late = r#"{"kind":"track3_print","symbol_id":2,"now_ms":100,"recv_ms":90,"price":10,"size":1,"is_buy_aggressor":true}"#;
        let regressed = late.replace(r#""now_ms":100"#, r#""now_ms":98"#);
        assert_eq!(
            parse_replay_events(format!("{first}\n{late}").as_bytes())
                .unwrap()
                .len(),
            2
        );
        let err = parse_replay_events(format!("{first}\n\n{regressed}").as_bytes()).unwrap_err();
        assert!(err.to_string().contains("regressed at line 3"));
    }

    #[test]
    fn track03_replay_routes_ref_target_and_drops_foreign_or_stale_prints() {
        let cfg = Track03ShadowConfig {
            capital_usd: 10_000.0,
            daily_loss_limit_pct: 0.05,
            daily_loss_state_path: None,
            allowlisted_symbols: vec!["AAPL".to_string()],
            defense: None,
            declared_end_ms: None,
            terminal_drain_ms: None,
            capacity: None,
            session_calendar_mode: None,
            pre_rth_open_cancel_lead_ms: 0,
            rth_open_blackout_ms: 0,
            enable_lighter_public_trades: false,
            lighter_public_trades_ws_url: None,
            arms: vec![Track03ArmShadowConfig {
                symbol: "AAPL".to_string(),
                symbol_id: 1006,
                target_exchange_id: 1,
                ref_exchange_ids: vec![7],
                maker_fee_bps: 0.0,
                taker_fee_bps: 4.5,
                rebate_bps: 0.0,
                queue_ahead_fraction: 0.0,
                max_l1_depth_fraction: 1.0,
                ioc_exit_delay_ms: 0,
                cancel_delay_ms: 0,
                allowed_utc_sessions: Some(vec![
                    UtcSession::OvernightAsia,
                    UtcSession::UsExtended,
                    UtcSession::Weekend,
                    UtcSession::UsRth,
                ]),
                account_fee_status: "public_tier0_unverified".to_string(),
                lead_cancel_shield: Some(LeadVenueCancelShieldConfig {
                    adverse_move_bps: 1.5,
                    require_sweep_surge: true,
                    require_lead_book_collapse: false,
                    sweep_burst_window_ms: 500,
                    min_sweep_burst_notional_usd: 50.0,
                    min_sweep_burst_prints: 1,
                    anchor_window_ms: 500,
                    ..LeadVenueCancelShieldConfig::default()
                }),
                strategy: QueuePriorityMmConfig {
                    quote_notional_usd: 200.0,
                    max_position_notional_usd: 400.0,
                    lot_size: 0.01,
                    tick_size: 0.01,
                    min_notional_usd: 10.0,
                    lead_cancel_threshold_bps: 50.0,
                    max_book_age_ms: 500,
                    require_fresh_reference: false,
                    ..QueuePriorityMmConfig::default()
                },
                ..Track03ArmShadowConfig::default()
            }],
        };

        let run_seq = |extra: Vec<ReplayEvent>| -> Track03ShadowSession {
            let mut events = vec![
                ReplayEvent::Track3Ref {
                    symbol_id: 1006,
                    exchange_id: 7,
                    now_ms: 1_000,
                    bid: 99.99,
                    ask: 100.01,
                    bid_sz: Some(50.0),
                    ask_sz: Some(50.0),
                    recv_ms: Some(1_000),
                },
                ReplayEvent::Track3Bbo {
                    symbol_id: 1006,
                    now_ms: 1_010,
                    bid: 99.95,
                    ask: 100.05,
                    bid_sz: 50.0,
                    ask_sz: 50.0,
                    recv_ms: 1_010,
                    bids: None,
                    asks: None,
                    utc_day: Some(20_500),
                },
                ReplayEvent::Track3Ref {
                    symbol_id: 1006,
                    exchange_id: 7,
                    now_ms: 1_020,
                    bid: 99.95,
                    ask: 99.97,
                    bid_sz: Some(50.0),
                    ask_sz: Some(50.0),
                    recv_ms: Some(1_020),
                },
            ];
            events.extend(extra);
            let mut sess = Track03ShadowSession::new(cfg.clone(), 20_500).unwrap();
            for ev in events {
                dispatch_track03_event(&mut sess, ev).unwrap();
            }
            sess
        };

        // Foreign exchange_id=99 crossing print does NOT create target maker fill!
        let foreign = run_seq(vec![ReplayEvent::Track3Print {
            symbol_id: 1006,
            now_ms: 1_120,
            price: 99.90,
            size: 5.0,
            is_buy_aggressor: false,
            recv_ms: Some(1_120),
            venue_clock: None,
            utc_day: Some(20_500),
            exchange_id: Some(99),
        }])
        .report();
        assert_eq!(foreign.maker_fills, 0);
        assert_eq!(foreign.lead_shield_cancels, 0);

        // Explicit target exchange_id=1 crossing print DOES create target maker fill!
        let target = run_seq(vec![ReplayEvent::Track3Print {
            symbol_id: 1006,
            now_ms: 1_120,
            price: 99.90,
            size: 5.0,
            is_buy_aggressor: false,
            recv_ms: Some(1_120),
            venue_clock: None,
            utc_day: Some(20_500),
            exchange_id: Some(1),
        }])
        .report();
        assert_eq!(target.maker_fills, 1);

        // Stale ref print (recv_ms 500 vs now_ms 1_120 -> age 620 > 500) is dropped.
        let stale_ref = run_seq(vec![ReplayEvent::Track3Print {
            symbol_id: 1006,
            now_ms: 1_120,
            price: 99.96,
            size: 1.0,
            is_buy_aggressor: false,
            recv_ms: Some(500),
            venue_clock: None,
            utc_day: Some(20_500),
            exchange_id: Some(7),
        }])
        .report();
        assert_eq!(stale_ref.lead_shield_cancels, 0);

        // Fresh ref print at +100ms cancels immediately with no extra BBO tick!
        let fresh_ref = run_seq(vec![ReplayEvent::Track3Print {
            symbol_id: 1006,
            now_ms: 1_120,
            price: 99.96,
            size: 1.0,
            is_buy_aggressor: false,
            recv_ms: Some(1_120),
            venue_clock: None,
            utc_day: Some(20_500),
            exchange_id: Some(7),
        }])
        .report();
        assert!(fresh_ref.lead_shield_cancels >= 1);
        assert_eq!(fresh_ref.maker_fills, 0);
    }

    #[test]
    fn track03_ref_missing_depth_fails_closed_when_collapse_enabled() {
        let mk_cfg = |require_collapse: bool| Track03ShadowConfig {
            capital_usd: 10_000.0,
            daily_loss_limit_pct: 0.05,
            daily_loss_state_path: None,
            allowlisted_symbols: vec!["AAPL".to_string()],
            defense: None,
            declared_end_ms: None,
            terminal_drain_ms: None,
            capacity: None,
            session_calendar_mode: None,
            pre_rth_open_cancel_lead_ms: 0,
            rth_open_blackout_ms: 0,
            enable_lighter_public_trades: false,
            lighter_public_trades_ws_url: None,
            arms: vec![Track03ArmShadowConfig {
                symbol: "AAPL".to_string(),
                symbol_id: 1006,
                target_exchange_id: 1,
                ref_exchange_ids: vec![7],
                maker_fee_bps: 0.0,
                taker_fee_bps: 4.5,
                rebate_bps: 0.0,
                queue_ahead_fraction: 0.0,
                max_l1_depth_fraction: 1.0,
                ioc_exit_delay_ms: 0,
                cancel_delay_ms: 0,
                allowed_utc_sessions: Some(vec![UtcSession::UsRth]),
                account_fee_status: "public_tier0_unverified".to_string(),
                lead_cancel_shield: Some(LeadVenueCancelShieldConfig {
                    adverse_move_bps: 1.5,
                    require_lead_book_collapse: require_collapse,
                    require_sweep_surge: !require_collapse,
                    ..LeadVenueCancelShieldConfig::default()
                }),
                strategy: QueuePriorityMmConfig {
                    quote_notional_usd: 200.0,
                    max_position_notional_usd: 400.0,
                    lot_size: 0.01,
                    tick_size: 0.01,
                    min_notional_usd: 10.0,
                    lead_cancel_threshold_bps: 50.0,
                    max_book_age_ms: 500,
                    require_fresh_reference: false,
                    ..QueuePriorityMmConfig::default()
                },
                ..Track03ArmShadowConfig::default()
            }],
        };

        let missing_depth = ReplayEvent::Track3Ref {
            symbol_id: 1006,
            exchange_id: 7,
            now_ms: 1_000,
            bid: 99.99,
            ask: 100.01,
            bid_sz: None,
            ask_sz: None,
            recv_ms: Some(1_000),
        };
        let mut s_strict = Track03ShadowSession::new(mk_cfg(true), 20_500).unwrap();
        assert!(dispatch_track03_event(&mut s_strict, missing_depth.clone()).is_err());

        let mut s_relaxed = Track03ShadowSession::new(mk_cfg(false), 20_500).unwrap();
        assert!(dispatch_track03_event(&mut s_relaxed, missing_depth).is_ok());
    }

    #[test]
    fn track03_replay_barrier_retires_target_quotes_and_records_ref_drop() {
        let mut cfg = Track03ShadowConfig {
            capital_usd: 10_000.0,
            daily_loss_limit_pct: 0.05,
            allowlisted_symbols: vec!["AAPL".to_string()],
            arms: vec![Track03ArmShadowConfig {
                symbol: "AAPL".to_string(),
                symbol_id: 1006,
                target_exchange_id: 8,
                ref_exchange_ids: vec![7],
                queue_ahead_fraction: 0.0,
                max_l1_depth_fraction: 1.0,
                cancel_delay_ms: 300,
                allowed_utc_sessions: None,
                account_fee_status: "verified_account_tier".to_string(),
                strategy: QueuePriorityMmConfig {
                    quote_notional_usd: 100.0,
                    max_position_notional_usd: 200.0,
                    lot_size: 0.01,
                    tick_size: 0.01,
                    min_notional_usd: 10.0,
                    min_penny_spread_ticks: 99,
                    min_entry_edge_bps: 0.05,
                    max_book_age_ms: 5_000,
                    require_fresh_reference: false,
                    ..QueuePriorityMmConfig::default()
                },
                ..Track03ArmShadowConfig::default()
            }],
            ..Track03ShadowConfig::default()
        };
        cfg.arms[0].strategy.submit_rtt_ms = 0.0;
        let t0 = 1_798_500_000_000_u64;
        let day = utc_day_from_ms(t0);
        let mut session = Track03ShadowSession::new(cfg, day).unwrap();

        let bbo_ev: ReplayEvent = serde_json::from_str(&format!(
            r#"{{"kind":"track3_bbo","symbol_id":1006,"now_ms":{t0},"bid":99.98,"ask":100.02,"bid_sz":20.0,"ask_sz":20.0,"recv_ms":{t0}}}"#
        ))
        .unwrap();
        dispatch_track03_event(&mut session, bbo_ev).unwrap();
        assert!(session.report().orders_placed >= 2);

        // Reference venue barrier records a crossed/disconnect drop without canceling target quotes.
        let ref_bar: ReplayEvent = serde_json::from_str(&format!(
            r#"{{"kind":"track3_barrier","symbol_id":1006,"now_ms":{},"exchange_id":7,"reason":"disconnect"}}"#,
            t0 + 50
        ))
        .unwrap();
        dispatch_track03_event(&mut session, ref_bar).unwrap();
        assert_eq!(session.report().arms[0].ref_feeds[0].crossed_book_drops, 1);
        assert_eq!(session.report().cancels, 0);

        // Target venue barrier schedules cancellation of all resting quotes; after cancel_delay_ms (300ms),
        // an aggressive trade-through print cannot fill the retired quotes.
        let tgt_bar: ReplayEvent = serde_json::from_str(&format!(
            r#"{{"kind":"track3_barrier","symbol_id":1006,"now_ms":{},"exchange_id":8,"reason":"gap"}}"#,
            t0 + 100
        ))
        .unwrap();
        dispatch_track03_event(&mut session, tgt_bar).unwrap();
        assert!(session.report().cancels >= 2);

        let late_print: ReplayEvent = serde_json::from_str(&format!(
            r#"{{"kind":"track3_print","symbol_id":1006,"now_ms":{},"price":99.50,"size":10.0,"is_buy_aggressor":false,"recv_ms":{}}}"#,
            t0 + 450,
            t0 + 450
        ))
        .unwrap();
        dispatch_track03_event(&mut session, late_print).unwrap();
        assert_eq!(session.report().maker_fills, 0);
    }
}
