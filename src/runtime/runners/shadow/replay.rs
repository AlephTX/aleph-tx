use super::{ReplayEvent, ShadowOutput, TrackKind, load_toml};
use crate::strategy::track_shadow::{
    LeadLagTouch, MakerTouch, Track01BboConfirmInput, Track01ShadowConfig, Track01ShadowSession,
    Track02MakerTradePrintInput, Track02ShadowConfig, Track02ShadowSession, Track03ShadowConfig,
    Track03ShadowSession, Track03Touch, Track03TradePrintInput, utc_day_from_ms,
};
use aleph_domain::Clock;
use anyhow::{Context, Result, bail};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;

fn read_replay_events(path: &Path) -> Result<Vec<ReplayEvent>> {
    let file = fs::File::open(path).with_context(|| format!("open replay {}", path.display()))?;
    let reader = BufReader::new(file);
    let mut events = Vec::new();
    for (line_idx, line) in reader.lines().enumerate() {
        let line =
            line.with_context(|| format!("read line {} of {}", line_idx + 1, path.display()))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let ev: ReplayEvent = serde_json::from_str(trimmed)
            .with_context(|| format!("parse event at {}:{}", path.display(), line_idx + 1))?;
        events.push(ev);
    }
    Ok(events)
}

/// Run deterministic JSONL replay for Track 01, 02, or 03 using `clock` for fallback UTC day.
pub fn run_replay<C: Clock>(
    track: TrackKind,
    config_path: &Path,
    replay_path: &Path,
    clock: &C,
) -> Result<ShadowOutput> {
    let events = read_replay_events(replay_path)?;
    let init_day = events.first().map_or_else(
        || utc_day_from_ms(clock.now_unix_ms()),
        ReplayEvent::initial_utc_day,
    );

    match track {
        TrackKind::Track01 => replay_track01(config_path, events, init_day),
        TrackKind::Track02 => replay_track02(config_path, events, init_day),
        TrackKind::Track03 => replay_track03(config_path, events, init_day),
    }
}

fn replay_track01(
    config_path: &Path,
    events: Vec<ReplayEvent>,
    init_day: i32,
) -> Result<ShadowOutput> {
    let cfg: Track01ShadowConfig = load_toml(config_path)?;
    let mut session = Track01ShadowSession::new(cfg, init_day)?;
    for ev in events {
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
        } = ev
        else {
            bail!("Track 01 replay encountered non-Track1Bbo event");
        };
        let day = utc_day.unwrap_or_else(|| utc_day_from_ms(now_ms));
        let confirm_touch = match (confirm_bid, confirm_ask, confirm_recv_ms) {
            (Some(bid), Some(ask), Some(recv_ms)) => Some(LeadLagTouch { bid, ask, recv_ms }),
            _ => None,
        };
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
    Ok(ShadowOutput::Track01(session.report()))
}

fn replay_track02(
    config_path: &Path,
    events: Vec<ReplayEvent>,
    init_day: i32,
) -> Result<ShadowOutput> {
    let cfg: Track02ShadowConfig = load_toml(config_path)?;
    let mut session = Track02ShadowSession::new(cfg, init_day)?;
    for ev in events {
        match ev {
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

fn replay_track03(
    config_path: &Path,
    events: Vec<ReplayEvent>,
    init_day: i32,
) -> Result<ShadowOutput> {
    let cfg: Track03ShadowConfig = load_toml(config_path)?;
    let mut session = Track03ShadowSession::new(cfg, init_day)?;
    for ev in events {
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
                utc_day,
                exchange_id,
            } => {
                if let Some(exch_id) = exchange_id
                    && session
                        .config()
                        .arms
                        .iter()
                        .any(|a| a.symbol_id == symbol_id && a.ref_exchange_ids.contains(&exch_id))
                {
                    let _ = session.on_reference_trade_print(
                        symbol_id,
                        exch_id,
                        now_ms,
                        price,
                        size,
                        is_buy_aggressor,
                    );
                } else {
                    let day = utc_day.unwrap_or_else(|| utc_day_from_ms(now_ms));
                    let _ = session.on_trade_print(Track03TradePrintInput {
                        symbol_id,
                        now_ms,
                        price,
                        size,
                        is_buy_aggressor,
                        recv_ms: recv_ms.unwrap_or(now_ms),
                        utc_day: day,
                    })?;
                }
            }
            _ => {
                bail!("Track 03 replay encountered non-Track3 event");
            }
        }
    }
    Ok(ShadowOutput::Track03(session.report()))
}
