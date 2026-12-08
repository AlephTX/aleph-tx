//! Deterministic 10,000-step randomized invariant fuzzers for `UnifiedOms`,
//! durable dual-leg `ExecutionJournal`, and lock-free `ShmReader` Seqlock concurrency.

use crate::execution::{
    LatencyTrace, OmsFill, OmsOrderIdRef, OmsRejectedRequest, OmsSide, OmsTimeInForce, UnifiedOms,
    VenueId, VenueMarketId,
};
use crate::hedging::durable::{
    ExecutionFill, ExecutionJournal, LegIdentity, LegLimits, OrderAcknowledgement, OrderTerminal,
    PositionEvidence, Reconciliation, SessionSpec, VenuePriceRules, audit_journal,
};
use crate::hedging::{HedgeSide, Leg, OrderIntent, OrderStatus};
use crate::shm_reader::{NUM_EXCHANGES, NUM_SYMBOLS, SHM_MAGIC_V12, ShmBboMessage, ShmReader};
use crate::transport::RejectEffect;
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering, fence};
use std::sync::{Arc, Barrier};

struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn gen_range(&mut self, upper: u64) -> u64 {
        if upper == 0 {
            0
        } else {
            self.next_u64() % upper
        }
    }
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("aleph-inv-{tag}-{}", uuid::Uuid::new_v4()));
        Self(p)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone)]
struct SimOrderMeta {
    cid: String,
    venue: VenueId,
    market: VenueMarketId,
    side: OmsSide,
    qty: Decimal,
    prev_filled: Decimal,
    next_fill_seq: u64,
    recorded_trades: Vec<String>,
}

#[test]
fn unified_oms_10000_step_randomized_invariants() {
    const STEPS: usize = 10_000;
    let mut rng = SplitMix64::new(0xA1E9_4700_0001);
    let mut oms = UnifiedOms::with_capacities(2_048, 256);
    let mut tracked: Vec<SimOrderMeta> = Vec::new();
    let mut prev_filled_by_cid: HashMap<String, Decimal> = HashMap::new();
    let mut next_order_idx = 0_u64;

    let venues = [VenueId(1), VenueId(2)];
    let markets = [VenueMarketId(10), VenueMarketId(20)];

    for step in 0..STEPS {
        let can_create = tracked.len() < 24 || rng.gen_range(10) < 3;
        if tracked.is_empty() || can_create {
            next_order_idx += 1;
            let cid = format!("oms-{next_order_idx}");
            let venue = venues[rng.gen_range(2) as usize];
            let market = markets[rng.gen_range(2) as usize];
            let side = if rng.gen_range(2) == 0 {
                OmsSide::Buy
            } else {
                OmsSide::Sell
            };
            let lots = (rng.gen_range(10) + 1) as i64;
            let qty = Decimal::new(lots, 1);
            oms.submit_create(crate::execution::OmsCreateRequest {
                client_id: cid.clone(),
                venue_id: venue,
                market_id: market,
                side,
                time_in_force: OmsTimeInForce::Gtt,
                reduce_only: false,
                price: Decimal::new(10_000, 2),
                qty,
                trace: LatencyTrace::new(),
            })
            .expect("unique order creation succeeds");
            prev_filled_by_cid.insert(cid.clone(), Decimal::ZERO);
            tracked.push(SimOrderMeta {
                cid,
                venue,
                market,
                side,
                qty,
                prev_filled: Decimal::ZERO,
                next_fill_seq: 0,
                recorded_trades: Vec::new(),
            });
        } else {
            let idx = rng.gen_range(tracked.len() as u64) as usize;
            let mut meta = tracked[idx].clone();
            let cid_ref = OmsOrderIdRef::ClientId(&meta.cid);
            let op = rng.gen_range(7);
            match op {
                0 => {
                    let oid = format!("v-{}", meta.cid);
                    let _ = oms.on_gateway_accepted_202(&meta.cid, Some(&oid));
                }
                1 => {
                    let oid = format!("v-{}", meta.cid);
                    let _ = oms.on_exchange_open(
                        cid_ref,
                        Some(&oid),
                        Decimal::new(10_000, 2),
                        meta.qty,
                    );
                }
                2 | 3 => {
                    let rem = (meta.qty - meta.prev_filled).max(Decimal::ZERO);
                    if rem > Decimal::ZERO {
                        let part = Decimal::new(1, 1).min(rem);
                        let duplicate = !meta.recorded_trades.is_empty() && rng.gen_range(5) == 0;
                        let trade_id = if duplicate {
                            meta.recorded_trades[0].clone()
                        } else {
                            meta.next_fill_seq += 1;
                            format!("t-{}-{}", meta.cid, meta.next_fill_seq)
                        };
                        let res = oms.on_fill(OmsFill {
                            trade_id: trade_id.clone(),
                            order_id: None,
                            client_id: Some(meta.cid.clone()),
                            venue_id: meta.venue,
                            market_id: meta.market,
                            side: meta.side,
                            fill_qty: part,
                            fill_price: Decimal::new(10_000, 2),
                            fee: Decimal::ZERO,
                            timestamp_ns: (step as u64 + 1) * 1_000,
                        });
                        if let Ok(out) = res {
                            assert_eq!(out.duplicate_fill, duplicate);
                            if !duplicate {
                                meta.recorded_trades.push(trade_id);
                                meta.prev_filled += part;
                            }
                        }
                    }
                }
                4 => {
                    let _ = oms.request_cancel(cid_ref);
                    if let Some(o) = oms.get_by_client_id(&meta.cid) {
                        assert!(o.reserved_qty >= o.remaining_qty);
                    }
                }
                5 => {
                    let effect = match rng.gen_range(3) {
                        0 => RejectEffect::OriginalRemoved,
                        1 => RejectEffect::OriginalSurvives,
                        _ => RejectEffect::Unknown,
                    };
                    let req = if rng.gen_range(2) == 0 {
                        OmsRejectedRequest::Cancel
                    } else {
                        OmsRejectedRequest::Place
                    };
                    let _ = oms.on_exchange_rejected(cid_ref, req, effect, "sim_reject", None);
                    if req == OmsRejectedRequest::Cancel
                        && effect == RejectEffect::Unknown
                        && let Some(o) = oms.get_by_client_id(&meta.cid)
                        && o.state.is_active()
                    {
                        assert!(
                            o.reserved_qty >= o.remaining_qty,
                            "ambiguous cancel reject must retain worst-case reserve"
                        );
                    }
                }
                _ => {
                    let known_fill = (rng.gen_range(2) == 0).then_some(meta.prev_filled);
                    let _ = oms.on_exchange_canceled(cid_ref, None, known_fill);
                    let _ = oms.confirm_fill_coverage(cid_ref, meta.prev_filled);
                }
            }
            tracked[idx] = meta.clone();
            if oms
                .get_by_client_id(&meta.cid)
                .is_none_or(|o| o.state.is_terminal() && o.reserved_qty.is_zero())
            {
                tracked.swap_remove(idx);
            }
        }

        // Global invariants checked after EVERY step:
        let mut expected_total = Decimal::ZERO;
        for m in &tracked {
            if let Some(order) = oms.get_by_client_id(&m.cid) {
                let prev = prev_filled_by_cid
                    .get(&m.cid)
                    .copied()
                    .unwrap_or(Decimal::ZERO);
                assert!(
                    order.filled_qty >= prev,
                    "step {step}: filled_qty decreased for {}",
                    m.cid
                );
                prev_filled_by_cid.insert(m.cid.clone(), order.filled_qty);
                assert!(order.reserved_qty >= Decimal::ZERO);
                assert!(order.reserved_qty >= order.remaining_qty);
                expected_total += order.reserved_qty;
            }
        }
        assert!(
            oms.total_reserved_qty(None, None) >= expected_total,
            "step {step}: OMS aggregate reserve fell below live tracked reservations"
        );
    }
}

fn durable_spec() -> SessionSpec {
    SessionSpec {
        session_id: uuid::Uuid::new_v4().to_string(),
        legs: [
            LegLimits {
                identity: LegIdentity {
                    venue: "arcus".into(),
                    network: "testnet".into(),
                    account: "0x1111111111111111111111111111111111111111".into(),
                    subaccount: Some(2),
                    market: "ANT-USD".into(),
                    market_id: 88,
                },
                quote_asset: "USDG".into(),
                quantity_step: Decimal::new(1, 3),
                max_position_base: Decimal::new(20, 0),
                max_order_notional: Decimal::new(500, 0),
                price_rules: VenuePriceRules::Arcus {
                    tick_size: Decimal::new(1, 2),
                    tick_tiers: vec![],
                },
                quote_budget: Decimal::new(5_000, 0),
                max_fee_rate: Decimal::new(1, 3),
            },
            LegLimits {
                identity: LegIdentity {
                    venue: "trade_xyz".into(),
                    network: "testnet".into(),
                    account: "0x2222222222222222222222222222222222222222".into(),
                    subaccount: None,
                    market: "xyz:ANT".into(),
                    market_id: 100088,
                },
                quote_asset: "USDC".into(),
                quantity_step: Decimal::new(1, 2),
                max_position_base: Decimal::new(20, 0),
                max_order_notional: Decimal::new(500, 0),
                price_rules: VenuePriceRules::TradeXyz { sz_decimals: 2 },
                quote_budget: Decimal::new(5_000, 0),
                max_fee_rate: Decimal::new(1, 3),
            },
        ],
        max_unhedged_base: Decimal::new(3, 0),
        max_observation_age_us: 1_000_000,
    }
}

#[derive(Clone)]
struct DurableOrderTrack {
    id: String,
    leg: Leg,
    qty: Decimal,
    filled: Decimal,
    acked: bool,
    terminal: bool,
    fill_seq: u64,
}

#[test]
fn durable_journal_randomized_persistence_and_recovery_invariants() {
    const STEPS: usize = 400;
    let temp = TempDirGuard::new("durable");
    let spec = durable_spec();
    let mut journal =
        ExecutionJournal::create(&temp.0, spec.clone(), 100).expect("create durable journal");

    let mut now_us = 1_000_u64;
    let mut rng = SplitMix64::new(0xD0BA_1E55_0002);
    let mut orders: Vec<DurableOrderTrack> = Vec::new();
    let mut covered_trades: [Vec<String>; 2] = [Vec::new(), Vec::new()];
    let mut next_id = 0_u64;

    let do_reconcile = |j: &mut ExecutionJournal, trades: &[Vec<String>; 2], ts: &mut u64| {
        *ts += 10;
        let proof = Reconciliation {
            observed_sequence: j.sequence(),
            legs: std::array::from_fn(|i| PositionEvidence {
                identity: spec.legs[i].identity.clone(),
                request_started_us: *ts,
                received_at_us: *ts + 1,
                position_venue_at_us: *ts,
                fills_complete_through_venue_us: *ts,
                covered_trade_ids: trades[i].clone(),
                open_order_ids: Vec::new(),
                position_base: j.positions()[i],
            }),
        };
        j.reconcile(proof, *ts + 2)
            .expect("synthetic matching reconciliation succeeds");
    };
    do_reconcile(&mut journal, &covered_trades, &mut now_us);

    for step in 0..STEPS {
        now_us += 10;
        let active_count = orders.iter().filter(|o| !o.terminal).count();
        if active_count == 0 || (active_count < 3 && rng.gen_range(10) < 4) {
            next_id += 1;
            let id = format!("dur-{next_id}");
            let leg = if rng.gen_range(2) == 0 {
                Leg::Primary
            } else {
                Leg::Hedge
            };
            let pos = journal.positions();
            let net = pos[0] + pos[1];
            let side = if net > Decimal::new(1, 0) {
                HedgeSide::Sell
            } else if net < Decimal::new(-1, 0) || rng.gen_range(2) == 0 {
                HedgeSide::Buy
            } else {
                HedgeSide::Sell
            };
            let qty = Decimal::new((rng.gen_range(5) + 1) as i64 * 10, 2);
            let px = Decimal::new(10_000, 2);
            let intent = OrderIntent {
                client_order_id: id.clone(),
                venue: spec.legs[usize::from(leg == Leg::Hedge)]
                    .identity
                    .venue
                    .clone(),
                instrument: "ANT".into(),
                leg,
                side,
                base_quantity: qty,
                limit_price: px,
                immediate_or_cancel: leg == Leg::Hedge,
            };
            if journal
                .prepare_intent(
                    intent,
                    false,
                    (side == HedgeSide::Sell).then_some(px),
                    now_us,
                )
                .is_ok()
            {
                orders.push(DurableOrderTrack {
                    id,
                    leg,
                    qty,
                    filled: Decimal::ZERO,
                    acked: false,
                    terminal: false,
                    fill_seq: 0,
                });
            }
        } else {
            let live_indices: Vec<usize> = orders
                .iter()
                .enumerate()
                .filter_map(|(i, o)| (!o.terminal).then_some(i))
                .collect();
            if !live_indices.is_empty() {
                let idx = live_indices[rng.gen_range(live_indices.len() as u64) as usize];
                let mut ord = orders[idx].clone();
                let leg_idx = usize::from(ord.leg == Leg::Hedge);
                let identity = spec.legs[leg_idx].identity.clone();
                let oid = format!("exch-{}", ord.id);
                if !ord.acked {
                    journal
                        .acknowledge(
                            OrderAcknowledgement {
                                identity,
                                logical_id: ord.id.clone(),
                                exchange_order_id: oid,
                            },
                            now_us,
                        )
                        .expect("ack succeeds");
                    ord.acked = true;
                } else {
                    let rem = ord.qty - ord.filled;
                    if rem > Decimal::ZERO && rng.gen_range(3) != 0 {
                        ord.fill_seq += 1;
                        let part = Decimal::new(10, 2).min(rem);
                        let trade_id = format!("tr-{}-{}", ord.id, ord.fill_seq);
                        journal
                            .record_fill(
                                ExecutionFill {
                                    identity,
                                    logical_id: ord.id.clone(),
                                    exchange_order_id: oid,
                                    trade_id: trade_id.clone(),
                                    venue_at_us: now_us,
                                    quantity: part,
                                    price: Decimal::new(10_000, 2),
                                    fee: Decimal::new(1, 3),
                                    fee_asset: spec.legs[leg_idx].quote_asset.clone(),
                                },
                                now_us + 1,
                            )
                            .expect("fill succeeds");
                        covered_trades[leg_idx].push(trade_id);
                        ord.filled += part;
                    } else {
                        let status = if ord.filled == ord.qty {
                            OrderStatus::Filled
                        } else {
                            OrderStatus::Canceled
                        };
                        journal
                            .record_terminal(
                                OrderTerminal {
                                    identity,
                                    logical_id: ord.id.clone(),
                                    exchange_order_id: Some(oid),
                                    status,
                                    cumulative_filled: ord.filled,
                                    venue_at_us: now_us,
                                },
                                now_us + 1,
                            )
                            .expect("terminal succeeds");
                        ord.terminal = true;
                    }
                }
                orders[idx] = ord;
            }
        }

        if step % 250 == 249
            && orders.iter().all(|o| o.terminal)
            && journal.requires_reconciliation()
        {
            do_reconcile(&mut journal, &covered_trades, &mut now_us);
        }

        let (legs_exp, net_exp) = journal.exposure().expect("exposure computable");
        let pos = journal.positions();
        for (i, leg_e) in legs_exp.iter().enumerate() {
            assert!(
                leg_e.minimum_base <= pos[i] && pos[i] <= leg_e.maximum_base,
                "step {step}: leg {i} pos {} outside [{}, {}]",
                pos[i],
                leg_e.minimum_base,
                leg_e.maximum_base
            );
        }
        let net_pos = pos[0] + pos[1];
        assert!(
            net_exp.minimum_base <= net_pos && net_pos <= net_exp.maximum_base,
            "step {step}: net pos {net_pos} outside [{}, {}]",
            net_exp.minimum_base,
            net_exp.maximum_base
        );
    }

    let final_positions = journal.positions();
    drop(journal);
    let audit = audit_journal(&temp.0, &spec).expect("audit succeeds");
    assert!(!audit.restart_allowed);
    let recovered =
        ExecutionJournal::recover(&temp.0, &spec, now_us + 10).expect("recover succeeds");
    assert_eq!(recovered.positions(), final_positions);
}

#[test]
fn shm_reader_multi_reader_seqlock_stress_never_yields_torn_frames() {
    const ITERATIONS: u64 = 20_000;
    const SYM: u16 = 0;
    const EXCH: usize = 1;
    const SLOT_SIZE: usize = std::mem::size_of::<ShmBboMessage>();
    const VERSION_SIZE: usize = 8;

    let path = std::env::temp_dir().join(format!("aleph-shm-inv-{}", uuid::Uuid::new_v4()));
    let total_len = NUM_SYMBOLS * VERSION_SIZE + 2 * NUM_EXCHANGES * SLOT_SIZE;
    let mut init_buf = vec![0u8; total_len];
    let magic_offset = NUM_SYMBOLS * VERSION_SIZE + 48;
    init_buf[magic_offset..magic_offset + 16].copy_from_slice(&SHM_MAGIC_V12);
    std::fs::write(&path, &init_buf).unwrap();

    let barrier = Arc::new(Barrier::new(3));
    let done = Arc::new(AtomicBool::new(false));
    let path_str = path.to_str().unwrap().to_owned();

    let mut handles = Vec::new();
    for _reader_idx in 0..2 {
        let p = path_str.clone();
        let b = Arc::clone(&barrier);
        let d = Arc::clone(&done);
        handles.push(std::thread::spawn(move || {
            let mut r = ShmReader::open(&p, 2).unwrap();
            b.wait();
            while !d.load(Ordering::Acquire) {
                let slots = r.read_all_exchanges(SYM);
                let msg = &slots[EXCH].1;
                if msg.timestamp_ns != 0 {
                    assert_eq!(msg.exchange_id, EXCH as u8);
                    assert_eq!(msg.symbol_id, SYM);
                    assert!((msg.ask_price - (msg.bid_price + 2.0)).abs() <= 1e-12);
                    assert!((msg.bid_size - msg.bid_price * 4.0).abs() <= 1e-12);
                }
            }
        }));
    }

    let writer_path = path.clone();
    let writer = std::thread::spawn(move || {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&writer_path)
            .unwrap();
        // SAFETY: `file` was opened read/write, so mapping it mutable is valid.
        let mut mmap = unsafe { memmap2::MmapMut::map_mut(&file) }.unwrap();
        let base_ptr = mmap.as_mut_ptr();
        let slot_offset =
            NUM_SYMBOLS * VERSION_SIZE + (SYM as usize * NUM_EXCHANGES + EXCH) * SLOT_SIZE;

        barrier.wait();
        for step in 1..=ITERATIONS {
            let bid_price = 500.0 + (step % 250) as f64;
            let bid_size = bid_price * 4.0;
            let ask_price = bid_price + 2.0;
            let ask_size = bid_price * 5.0;
            let ts_ns = step * 100;
            let header = 1u32 | ((EXCH as u32) << 8) | ((SYM as u32) << 16);

            // SAFETY: `slot_offset` addresses the BBO slot inside the mapped file.
            unsafe {
                let slot_ptr = base_ptr.add(slot_offset).cast::<ShmBboMessage>();
                let seq_ptr = slot_ptr.cast::<AtomicU32>();
                let prev = (*seq_ptr).fetch_add(1, Ordering::AcqRel);
                fence(Ordering::Release);
                (*slot_ptr.byte_add(4).cast::<AtomicU32>())
                    .store(header.to_le(), Ordering::Release);
                (*slot_ptr.byte_add(8).cast::<AtomicU64>()).store(ts_ns, Ordering::Release);
                (*slot_ptr.byte_add(16).cast::<AtomicU64>())
                    .store(bid_price.to_bits(), Ordering::Release);
                (*slot_ptr.byte_add(24).cast::<AtomicU64>())
                    .store(bid_size.to_bits(), Ordering::Release);
                (*slot_ptr.byte_add(32).cast::<AtomicU64>())
                    .store(ask_price.to_bits(), Ordering::Release);
                (*slot_ptr.byte_add(40).cast::<AtomicU64>())
                    .store(ask_size.to_bits(), Ordering::Release);
                (*seq_ptr).store(prev.wrapping_add(2), Ordering::Release);
            }
        }
        done.store(true, Ordering::Release);
    });

    writer.join().unwrap();
    for h in handles {
        h.join().unwrap();
    }
    std::fs::remove_file(path).unwrap();
}
