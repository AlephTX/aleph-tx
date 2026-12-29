#[path = "shm_public_trades.rs"]
mod shm_public_trades;

use super::{ShadowOutput, ShmSlotDecode, TrackKind, decode_shm_slot, load_toml, read_shm_slots};
use crate::runtime::app_harness::{ShutdownLatch, lock_current_memory, pin_current_thread_core};
use crate::shm_reader::{NUM_SYMBOLS, ShmReader};
use crate::strategy::track_shadow::{
    LeadLagTouch, MakerTouch, Track01BboConfirmInput, Track01ShadowConfig, Track01ShadowSession,
    Track02MakerBboCrossInput, Track02ShadowConfig, Track02ShadowSession, Track03ShadowConfig,
    Track03ShadowSession, Track03Touch, utc_day_from_ms,
};
use aleph_abi::DEPTH_LEVELS;
use aleph_domain::{Clock, SystemClock};
use anyhow::Result;
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

struct ShadowSignalGuard {
    done_tx: Option<tokio::sync::oneshot::Sender<()>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl ShadowSignalGuard {
    fn spawn(latch: &ShutdownLatch) -> Option<Self> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()?;
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<bool>(1);
        let latch_clone = latch.clone();
        let handle = std::thread::Builder::new()
            .name("shadow-signal".to_owned())
            .spawn(move || {
                rt.block_on(async move {
                    let sig_task = match latch_clone.install_signal_handlers() {
                        Ok(task) => {
                            let _ = ready_tx.send(true);
                            task
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "shadow runner signal listener unavailable");
                            let _ = ready_tx.send(false);
                            return;
                        }
                    };
                    let _ = done_rx.await;
                    sig_task.abort();
                });
            })
            .ok()?;
        let _ = ready_rx.recv();
        Some(Self {
            done_tx: Some(done_tx),
            handle: Some(handle),
        })
    }
}

impl Drop for ShadowSignalGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.done_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Run the read-only SHM shadow observer with [`SystemClock`].
pub fn run_shm(
    track: TrackKind,
    config_path: &Path,
    shm_path: &str,
    duration_secs: u64,
    num_symbols: usize,
) -> Result<ShadowOutput> {
    let pin_core = std::env::var("ALEPH_PIN_CORE")
        .ok()
        .and_then(|v| v.parse::<usize>().ok());
    if let Err(err) = pin_current_thread_core(pin_core) {
        tracing::warn!(error = %err, "core affinity pinning skipped in shadow runner");
    }
    if let Err(err) = lock_current_memory() {
        tracing::warn!(error = %err, "mlockall(MCL_CURRENT) skipped in shadow runner");
    }
    let latch = ShutdownLatch::new();
    let _signal_guard = ShadowSignalGuard::spawn(&latch);
    run_shm_with_clock_and_latch(
        track,
        config_path,
        shm_path,
        duration_secs,
        num_symbols,
        &SystemClock,
        &latch,
    )
}

/// Run the read-only SHM shadow observer driven by `clock` (zero `Instant::now()`).
pub fn run_shm_with_clock<C: Clock>(
    track: TrackKind,
    config_path: &Path,
    shm_path: &str,
    duration_secs: u64,
    num_symbols: usize,
    clock: &C,
) -> Result<ShadowOutput> {
    let latch = ShutdownLatch::new();
    run_shm_with_clock_and_latch(
        track,
        config_path,
        shm_path,
        duration_secs,
        num_symbols,
        clock,
        &latch,
    )
}

/// Run the read-only SHM shadow observer driven by `clock`, stopping cleanly when `latch` triggers.
pub fn run_shm_with_clock_and_latch<C: Clock>(
    track: TrackKind,
    config_path: &Path,
    shm_path: &str,
    duration_secs: u64,
    num_symbols: usize,
    clock: &C,
    latch: &ShutdownLatch,
) -> Result<ShadowOutput> {
    let mut reader = ShmReader::open(shm_path, num_symbols)?;
    let depth_reader = super::depth::open_optional_depth_reader(shm_path, num_symbols);
    let start_mono_ns = clock.now_monotonic_ns().0;
    let deadline_ns =
        u64::try_from(Duration::from_secs(duration_secs).as_nanos()).unwrap_or(u64::MAX);
    let init_day = utc_day_from_ms(clock.now_unix_ms());

    match track {
        TrackKind::Track01 => shm_track01(
            &mut reader,
            depth_reader.as_ref(),
            config_path,
            init_day,
            start_mono_ns,
            deadline_ns,
            clock,
            latch,
        ),
        TrackKind::Track02 => shm_track02(
            &mut reader,
            depth_reader.as_ref(),
            config_path,
            init_day,
            start_mono_ns,
            deadline_ns,
            clock,
            latch,
        ),
        TrackKind::Track03 => shm_track03(
            &mut reader,
            depth_reader.as_ref(),
            config_path,
            init_day,
            start_mono_ns,
            deadline_ns,
            clock,
            latch,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn shm_track01<C: Clock>(
    reader: &mut ShmReader,
    depth_reader: Option<&aleph_shm::ShmDepthReader>,
    config_path: &Path,
    init_day: i32,
    start_mono_ns: u64,
    deadline_ns: u64,
    clock: &C,
    latch: &ShutdownLatch,
) -> Result<ShadowOutput> {
    let cfg: Track01ShadowConfig = load_toml(config_path)?;
    let mut session = Track01ShadowSession::new(cfg, init_day)?;
    let routes: HashMap<u16, (u8, Option<u8>, u8)> = session
        .arm_ids()
        .map(|(sym, r, t)| (sym, (r, session.arm_confirm_exchange_id(sym), t)))
        .collect();
    let mut last_depth_recv_ms: HashMap<u16, u64> =
        routes.keys().map(|&sid| (sid, 0_u64)).collect();
    while !latch.is_triggered()
        && clock.now_monotonic_ns().0.saturating_sub(start_mono_ns) < deadline_ns
    {
        let mut progressed = false;
        while let Some(symbol_id) = reader.try_poll() {
            let Some(&(ref_exch, confirm_exch, tgt_exch)) = routes.get(&symbol_id) else {
                continue;
            };
            progressed = true;
            let slots = read_shm_slots(
                reader,
                symbol_id,
                [ref_exch, tgt_exch].into_iter().chain(confirm_exch),
            );
            let ref_decoded = decode_shm_slot(&slots, ref_exch, symbol_id);
            let tgt_decoded = decode_shm_slot(&slots, tgt_exch, symbol_id);
            if matches!(ref_decoded, ShmSlotDecode::InvalidOrCrossed) {
                session.record_venue_crossed_drop(symbol_id, ref_exch);
            }
            if matches!(tgt_decoded, ShmSlotDecode::InvalidOrCrossed) {
                session.record_venue_crossed_drop(symbol_id, tgt_exch);
            }
            let confirm_touch = if let Some(c_exch) = confirm_exch {
                match decode_shm_slot(&slots, c_exch, symbol_id) {
                    ShmSlotDecode::Valid(c_slot) => Some(LeadLagTouch {
                        bid: c_slot.bid,
                        ask: c_slot.ask,
                        recv_ms: c_slot.recv_ms,
                    }),
                    ShmSlotDecode::InvalidOrCrossed => {
                        session.record_venue_crossed_drop(symbol_id, c_exch);
                        None
                    }
                    ShmSlotDecode::Empty => None,
                }
            } else {
                None
            };
            let (ShmSlotDecode::Valid(ref_slot), ShmSlotDecode::Valid(tgt_slot)) =
                (ref_decoded, tgt_decoded)
            else {
                continue;
            };
            if let (Some(dr), Some(prev_ms)) =
                (depth_reader, last_depth_recv_ms.get_mut(&symbol_id))
                && let Some(l2_snap) = super::depth::decode_aligned_l2_snapshot(
                    dr,
                    symbol_id,
                    tgt_exch,
                    &tgt_slot,
                    super::depth::DEFAULT_MAX_L2_L1_SKEW_MS,
                    prev_ms,
                )
            {
                session.on_target_l2_snapshot(symbol_id, &l2_snap);
            }
            let now_ms = clock.now_unix_ms();
            let _ = session.on_bbo_pair_with_confirm(Track01BboConfirmInput {
                symbol_id,
                now_ms,
                ref_touch: LeadLagTouch {
                    bid: ref_slot.bid,
                    ask: ref_slot.ask,
                    recv_ms: ref_slot.recv_ms,
                },
                confirm_touch,
                tgt_touch: LeadLagTouch {
                    bid: tgt_slot.bid,
                    ask: tgt_slot.ask,
                    recv_ms: tgt_slot.recv_ms,
                },
                tgt_bid_sz: tgt_slot.bid_sz,
                tgt_ask_sz: tgt_slot.ask_sz,
                utc_day: utc_day_from_ms(now_ms),
            })?;
        }
        if !progressed {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    Ok(ShadowOutput::Track01(session.report()))
}

#[allow(clippy::too_many_arguments)]
fn shm_track02<C: Clock>(
    reader: &mut ShmReader,
    depth_reader: Option<&aleph_shm::ShmDepthReader>,
    config_path: &Path,
    init_day: i32,
    start_mono_ns: u64,
    deadline_ns: u64,
    clock: &C,
    latch: &ShutdownLatch,
) -> Result<ShadowOutput> {
    let cfg: Track02ShadowConfig = load_toml(config_path)?;
    let mut session = Track02ShadowSession::new(cfg, init_day)?;
    session.set_fill_evidence_mode("shm_bbo_cross_diagnostic_no_trades");
    let routes: HashMap<u16, (u8, u8, u8)> = session
        .pair_ids()
        .map(|(sym, m, h, r)| (sym, (m, h, r)))
        .collect();
    let mut last_depth_recv_ms: HashMap<u16, u64> =
        routes.keys().map(|&sid| (sid, 0_u64)).collect();
    while !latch.is_triggered()
        && clock.now_monotonic_ns().0.saturating_sub(start_mono_ns) < deadline_ns
    {
        let mut progressed = false;
        while let Some(symbol_id) = reader.try_poll() {
            let Some(&(maker_exch, hedge_exch, ref_exch)) = routes.get(&symbol_id) else {
                continue;
            };
            progressed = true;
            let slots = read_shm_slots(reader, symbol_id, [ref_exch, maker_exch, hedge_exch]);
            let now_ms = clock.now_unix_ms();
            match decode_shm_slot(&slots, ref_exch, symbol_id) {
                ShmSlotDecode::Valid(ref_slot) => {
                    let _ = session.on_reference_touch(
                        symbol_id,
                        now_ms,
                        MakerTouch {
                            bid: ref_slot.bid,
                            ask: ref_slot.ask,
                            recv_ms: ref_slot.recv_ms,
                        },
                    );
                }
                ShmSlotDecode::InvalidOrCrossed => {
                    session.record_venue_crossed_drop(symbol_id, ref_exch);
                }
                ShmSlotDecode::Empty => {}
            }
            let maker_decoded = decode_shm_slot(&slots, maker_exch, symbol_id);
            let hedge_decoded = decode_shm_slot(&slots, hedge_exch, symbol_id);
            if matches!(maker_decoded, ShmSlotDecode::InvalidOrCrossed) {
                session.record_venue_crossed_drop(symbol_id, maker_exch);
            }
            if matches!(hedge_decoded, ShmSlotDecode::InvalidOrCrossed) {
                session.record_venue_crossed_drop(symbol_id, hedge_exch);
            }
            let (ShmSlotDecode::Valid(maker_slot), ShmSlotDecode::Valid(hedge_slot)) =
                (maker_decoded, hedge_decoded)
            else {
                session.clear_pair_quotes(symbol_id);
                continue;
            };
            let maker_touch = MakerTouch {
                bid: maker_slot.bid,
                ask: maker_slot.ask,
                recv_ms: maker_slot.recv_ms,
            };
            let hedge_touch = MakerTouch {
                bid: hedge_slot.bid,
                ask: hedge_slot.ask,
                recv_ms: hedge_slot.recv_ms,
            };
            let utc_day = utc_day_from_ms(now_ms);
            if let (Some(dr), Some(prev_ms)) =
                (depth_reader, last_depth_recv_ms.get_mut(&symbol_id))
                && let Some(l2_snap) = super::depth::decode_aligned_l2_snapshot(
                    dr,
                    symbol_id,
                    maker_exch,
                    &maker_slot,
                    super::depth::DEFAULT_MAX_L2_L1_SKEW_MS,
                    prev_ms,
                )
            {
                session.on_maker_l2_snapshot(symbol_id, &l2_snap);
            }
            let _ = session.on_maker_bbo_cross_diagnostic(Track02MakerBboCrossInput {
                symbol_id,
                now_ms,
                maker: maker_touch,
                maker_bid_sz: maker_slot.bid_sz,
                maker_ask_sz: maker_slot.ask_sz,
                hedge: hedge_touch,
                utc_day,
            })?;
            let _ = session.on_pair_books_with_l1(
                symbol_id,
                now_ms,
                maker_touch,
                hedge_touch,
                Some((hedge_slot.bid_sz, hedge_slot.ask_sz)),
                utc_day,
            )?;
        }
        if !progressed {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    Ok(ShadowOutput::Track02(session.report()))
}

#[allow(clippy::too_many_arguments)]
fn step_track03_shm_symbol<C: Clock>(
    reader: &mut ShmReader,
    depth_reader: Option<&aleph_shm::ShmDepthReader>,
    session: &mut Track03ShadowSession,
    trade_feeds: &shm_public_trades::Track03ShmTradeFeeds,
    last_depth_recv_ms: &mut HashMap<u16, u64>,
    symbol_id: u16,
    tgt_exch: u8,
    ref_exchs: &[u8],
    clock: &C,
) -> Result<()> {
    let slots = read_shm_slots(
        reader,
        symbol_id,
        ref_exchs.iter().copied().chain(std::iter::once(tgt_exch)),
    );
    let now_ms = clock.now_unix_ms();
    for &ref_exch in ref_exchs {
        match decode_shm_slot(&slots, ref_exch, symbol_id) {
            ShmSlotDecode::Valid(r_slot) => {
                let _ = session.on_reference_touch(
                    symbol_id,
                    ref_exch,
                    now_ms,
                    Track03Touch {
                        bid: r_slot.bid,
                        ask: r_slot.ask,
                        bid_sz: r_slot.bid_sz,
                        ask_sz: r_slot.ask_sz,
                        recv_ms: r_slot.recv_ms,
                    },
                );
            }
            ShmSlotDecode::InvalidOrCrossed => {
                session.record_venue_crossed_drop(symbol_id, ref_exch);
            }
            ShmSlotDecode::Empty => {}
        }
    }
    let tgt_decoded = decode_shm_slot(&slots, tgt_exch, symbol_id);
    if matches!(tgt_decoded, ShmSlotDecode::InvalidOrCrossed) {
        session.record_venue_crossed_drop(symbol_id, tgt_exch);
    }
    let ShmSlotDecode::Valid(tgt_slot) = tgt_decoded else {
        session.clear_arm_quotes(symbol_id, now_ms);
        return Ok(());
    };
    let trade_backed = trade_feeds.is_arm_trade_backed(symbol_id);
    if trade_backed && !trade_feeds.is_arm_ready(symbol_id) {
        session.clear_arm_quotes(symbol_id, now_ms);
        return Ok(());
    }
    let target_touch = Track03Touch {
        bid: tgt_slot.bid,
        ask: tgt_slot.ask,
        bid_sz: tgt_slot.bid_sz,
        ask_sz: tgt_slot.ask_sz,
        recv_ms: tgt_slot.recv_ms,
    };
    let utc_day = utc_day_from_ms(now_ms);
    if !trade_backed {
        let _ = session.on_bbo_cross_diagnostic(symbol_id, now_ms, target_touch, utc_day)?;
    }
    if let (Some(dr), Some(prev_ms)) = (depth_reader, last_depth_recv_ms.get_mut(&symbol_id))
        && let Some(l2_snap) = super::depth::decode_aligned_l2_snapshot(
            dr,
            symbol_id,
            tgt_exch,
            &tgt_slot,
            super::depth::DEFAULT_MAX_L2_L1_SKEW_MS,
            prev_ms,
        )
    {
        let mut bids = [(0.0_f64, 0.0_f64); DEPTH_LEVELS];
        let mut asks = [(0.0_f64, 0.0_f64); DEPTH_LEVELS];
        let nb = l2_snap.bids.as_slice().len().min(DEPTH_LEVELS);
        let na = l2_snap.asks.as_slice().len().min(DEPTH_LEVELS);
        for (dst, lvl) in bids.iter_mut().zip(l2_snap.bids.as_slice().iter()) {
            *dst = (lvl.price, lvl.size);
        }
        for (dst, lvl) in asks.iter_mut().zip(l2_snap.asks.as_slice().iter()) {
            *dst = (lvl.price, lvl.size);
        }
        let _ = session.on_target_l2_bbo(
            symbol_id,
            now_ms,
            &bids[..nb],
            &asks[..na],
            tgt_slot.recv_ms,
            utc_day,
        )?;
    } else {
        let _ = session.on_target_bbo(symbol_id, now_ms, target_touch, utc_day)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn shm_track03<C: Clock>(
    reader: &mut ShmReader,
    depth_reader: Option<&aleph_shm::ShmDepthReader>,
    config_path: &Path,
    init_day: i32,
    start_mono_ns: u64,
    deadline_ns: u64,
    clock: &C,
    latch: &ShutdownLatch,
) -> Result<ShadowOutput> {
    let cfg: Track03ShadowConfig = load_toml(config_path)?;
    cfg.validate()?;
    for arm in &cfg.arms {
        anyhow::ensure!(
            !arm.lead_cancel_shield
                .is_some_and(|s| s.require_sweep_surge),
            "arm '{}' lead_cancel_shield.require_sweep_surge is unsupported in live SHM mode (no live reference-venue trade feed)",
            arm.symbol
        );
    }
    let mut trade_feeds = shm_public_trades::Track03ShmTradeFeeds::open(&cfg)?;
    let mut session = Track03ShadowSession::new(cfg, init_day)?;
    session.set_fill_evidence_mode(if trade_feeds.is_active() {
        "shm_bbo_plus_lighter_public_trades"
    } else {
        "shm_bbo_cross_diagnostic_no_trades"
    });
    let routes: HashMap<u16, (u8, Vec<u8>)> = session
        .arm_ids()
        .map(|(sym, tgt, refs)| (sym, (tgt, refs.to_vec())))
        .collect();
    let mut last_depth_recv_ms: HashMap<u16, u64> =
        routes.keys().map(|&sym_id| (sym_id, 0_u64)).collect();
    let mut last_housekeep_ms: u64 = 0;
    while !latch.is_triggered()
        && clock.now_monotonic_ns().0.saturating_sub(start_mono_ns) < deadline_ns
    {
        let (mut progressed, newly_ready) =
            trade_feeds.drain_into_session(&mut session, clock.now_unix_ms())?;
        for sym_id in newly_ready {
            if let Some((tgt_exch, ref_exchs)) = routes.get(&sym_id) {
                step_track03_shm_symbol(
                    reader,
                    depth_reader,
                    &mut session,
                    &trade_feeds,
                    &mut last_depth_recv_ms,
                    sym_id,
                    *tgt_exch,
                    ref_exchs,
                    clock,
                )?;
            }
        }
        let mut polled = 0_usize;
        while polled < NUM_SYMBOLS
            && let Some(symbol_id) = reader.try_poll()
        {
            polled += 1;
            let Some((tgt_exch, ref_exchs)) = routes.get(&symbol_id) else {
                continue;
            };
            progressed = true;
            step_track03_shm_symbol(
                reader,
                depth_reader,
                &mut session,
                &trade_feeds,
                &mut last_depth_recv_ms,
                symbol_id,
                *tgt_exch,
                ref_exchs,
                clock,
            )?;
        }
        let hk_now_ms = clock.now_unix_ms();
        if hk_now_ms >= last_housekeep_ms.saturating_add(100) {
            last_housekeep_ms = hk_now_ms;
            let _ = session.on_wall_clock_housekeeping(hk_now_ms, utc_day_from_ms(hk_now_ms));
        }
        if !progressed {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    Ok(ShadowOutput::Track03(session.report()))
}

#[cfg(test)]
mod shm_isolation_tests {
    use super::super::{ShmSlotData, decode_shm_message};
    use super::*;
    use crate::shm_reader::{NUM_EXCHANGES, NUM_SYMBOLS, SHM_MAGIC_V12, ShmBboMessage};

    #[test]
    fn decode_shm_message_handles_none_mismatch_crossed_and_valid() {
        assert_eq!(decode_shm_message(None, 2, 1002), ShmSlotDecode::Empty);
        let mut msg = ShmBboMessage {
            seqlock: 2,
            msg_type: 1,
            exchange_id: 3,
            symbol_id: 1002,
            timestamp_ns: 1_794_712_726_000_000_000,
            bid_price: 100.0,
            bid_size: 5.0,
            ask_price: 100.2,
            ask_size: 4.0,
            ..ShmBboMessage::default()
        };
        assert_eq!(decode_shm_message(Some(msg), 2, 1002), ShmSlotDecode::Empty);
        msg.exchange_id = 2;
        msg.ask_price = 99.9;
        assert_eq!(
            decode_shm_message(Some(msg), 2, 1002),
            ShmSlotDecode::InvalidOrCrossed
        );
        msg.ask_price = 100.2;
        assert_eq!(
            decode_shm_message(Some(msg), 2, 1002),
            ShmSlotDecode::Valid(ShmSlotData {
                bid: 100.0,
                ask: 100.2,
                bid_sz: 5.0,
                ask_sz: 4.0,
                recv_ms: 1_794_712_726_000,
                feeder_receipt_ms: None,
            })
        );
        msg.set_feeder_receipt_ns(1_794_712_726_012_000_000);
        assert_eq!(
            decode_shm_message(Some(msg), 2, 1002),
            ShmSlotDecode::Valid(ShmSlotData {
                bid: 100.0,
                ask: 100.2,
                bid_sz: 5.0,
                ask_sz: 4.0,
                recv_ms: 1_794_712_726_000,
                feeder_receipt_ms: Some(1_794_712_726_012),
            })
        );
    }

    #[test]
    fn targeted_shadow_slot_decode_ignores_unrelated_stuck_exchange_seqlocks() {
        let dir = std::env::temp_dir().join(format!("shadow_iso_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bbo.shm");
        let hdr = NUM_SYMBOLS * 8;
        let slot_sz = std::mem::size_of::<ShmBboMessage>();
        let mut buf = vec![0_u8; hdr + NUM_SYMBOLS * NUM_EXCHANGES * slot_sz];
        buf[hdr + 48..hdr + 64].copy_from_slice(&SHM_MAGIC_V12);
        let sym = 1009_u16;
        let ts_ns = 1_797_548_355_000_000_000_u64;
        let msg = ShmBboMessage {
            seqlock: 2,
            msg_type: 1,
            exchange_id: 8,
            symbol_id: sym,
            timestamp_ns: ts_ns,
            bid_price: 500.0,
            bid_size: 2.0,
            ask_price: 500.2,
            ask_size: 3.0,
            ..ShmBboMessage::default()
        };
        let off = hdr + (usize::from(sym) * NUM_EXCHANGES + 8) * slot_sz;
        // SAFETY: `ShmBboMessage` is a `#[repr(C)]` plain struct of size `slot_sz`.
        let raw = unsafe {
            std::slice::from_raw_parts((&msg as *const ShmBboMessage).cast::<u8>(), slot_sz)
        };
        buf[off..off + slot_sz].copy_from_slice(raw);
        for stuck in [0_usize, 1, 7, 10] {
            let stuck_off = hdr + (usize::from(sym) * NUM_EXCHANGES + stuck) * slot_sz;
            buf[stuck_off..stuck_off + 4].copy_from_slice(&1_u32.to_le_bytes());
        }
        std::fs::write(&path, buf).unwrap();

        let mut reader = ShmReader::open(path.to_str().unwrap(), NUM_SYMBOLS).unwrap();
        let t0 = std::time::Instant::now();
        let decoded = decode_shm_message(reader.read_slot(sym, 8), 8, sym);
        assert!(matches!(decoded, ShmSlotDecode::Valid(_)));
        assert_eq!(reader.exhausted_spins(), 0);
        assert!(t0.elapsed() < Duration::from_millis(20));

        let slots = read_shm_slots(&mut reader, sym, [8, 7, 7, u8::MAX]);
        assert!(matches!(
            decode_shm_slot(&slots, 8, sym),
            ShmSlotDecode::Valid(_)
        ));
        assert_eq!(decode_shm_slot(&slots, 7, sym), ShmSlotDecode::Empty);
        assert_eq!(decode_shm_slot(&slots, u8::MAX, sym), ShmSlotDecode::Empty);
        assert_eq!(reader.exhausted_spins(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn triggered_shutdown_latch_exits_shm_loop_immediately_with_clean_report() {
        let dir = std::env::temp_dir().join(format!("shadow_latch_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bbo.shm");
        let hdr = NUM_SYMBOLS * 8;
        let slot_sz = std::mem::size_of::<ShmBboMessage>();
        let mut buf = vec![0_u8; hdr + NUM_SYMBOLS * NUM_EXCHANGES * slot_sz];
        buf[hdr + 48..hdr + 64].copy_from_slice(&SHM_MAGIC_V12);
        std::fs::write(&path, buf).unwrap();
        let cfg_path = dir.join("track01.toml");
        let arm = crate::strategy::track_shadow::Track01ArmShadowConfig {
            symbol: "ETH".to_owned(),
            ..Default::default()
        };
        let cfg = Track01ShadowConfig {
            allowlisted_symbols: vec![arm.symbol.clone()],
            arms: vec![arm],
            ..Track01ShadowConfig::default()
        };
        std::fs::write(&cfg_path, toml::to_string(&cfg).unwrap()).unwrap();

        let latch = ShutdownLatch::new();
        latch.trigger();
        let t0 = std::time::Instant::now();
        let out = run_shm_with_clock_and_latch(
            TrackKind::Track01,
            &cfg_path,
            path.to_str().unwrap(),
            60,
            NUM_SYMBOLS,
            &aleph_domain::SystemClock,
            &latch,
        )
        .unwrap();
        assert!(t0.elapsed() < Duration::from_secs(2));
        assert!(matches!(out, ShadowOutput::Track01(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
