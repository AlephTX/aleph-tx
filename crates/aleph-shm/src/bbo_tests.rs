use super::*;

#[cfg(not(loom))]
mod std_tests {
    use super::*;
    #[cfg(not(miri))]
    use std::sync::atomic::{AtomicBool, fence};
    #[cfg(not(miri))]
    use std::sync::{Arc, Barrier};

    #[cfg(not(miri))]
    fn reader(versions: &[u64]) -> ShmReader {
        let mut map = memmap2::MmapMut::map_anon(
            NUM_SYMBOLS * VERSION_SIZE + versions.len() * NUM_EXCHANGES * SLOT_SIZE,
        )
        .unwrap();
        for (i, value) in versions.iter().enumerate() {
            map[i * 8..i * 8 + 8].copy_from_slice(&value.to_ne_bytes());
        }
        let mmap = map.make_read_only().unwrap();
        let data = mmap.as_ptr();
        ShmReader::from_parts(ShmBacking::Mmap(mmap), data, versions.len())
    }

    #[cfg(not(miri))]
    #[test]
    fn polling_is_fair_when_first_symbol_is_continuously_updated() {
        let mut reader = reader(&[1, 1]);
        assert_eq!(reader.try_poll(), Some(0));
        reader.local_versions[0] = 0;
        assert_eq!(reader.try_poll(), Some(1));
        assert_eq!(reader.try_poll(), Some(0));
        assert_eq!(reader.try_poll(), None);
    }

    #[cfg(not(miri))]
    #[test]
    fn invalid_symbols_never_read_outside_mapping() {
        let mut reader = reader(&[1]);
        assert_eq!(reader.shared_version(u16::MAX), 0);
        assert_eq!(reader.local_version(u16::MAX), 0);
        assert_eq!(reader.read_all_exchanges(u16::MAX)[0].1.timestamp_ns, 0);
        assert_eq!(reader.shared_version(1), 0);
    }

    #[cfg(not(miri))]
    #[test]
    fn opening_truncated_matrix_fails() {
        let path = std::env::temp_dir().join(format!("aleph-bbo-{}", uuid::Uuid::new_v4()));
        std::fs::write(&path, [0u8; 64]).unwrap();
        assert!(ShmReader::open(path.to_str().unwrap(), 1).is_err());
        assert!(ShmReader::open(path.to_str().unwrap(), NUM_SYMBOLS + 1).is_err());
        std::fs::remove_file(path).unwrap();
    }

    #[cfg(not(miri))]
    #[test]
    fn rejects_mismatched_magic_and_misaddressed_slot() {
        let path = std::env::temp_dir().join(format!("aleph-bbo-magic-{}", uuid::Uuid::new_v4()));
        let mut buf = vec![0u8; NUM_SYMBOLS * VERSION_SIZE + 2 * NUM_EXCHANGES * SLOT_SIZE];
        std::fs::write(&path, &buf).unwrap();
        assert!(ShmReader::open(path.to_str().unwrap(), 2).is_err());

        let magic_offset = NUM_SYMBOLS * VERSION_SIZE + 48;
        buf[magic_offset..magic_offset + 16].copy_from_slice(b"ALEPHTX_SHM_V07\0");
        std::fs::write(&path, &buf).unwrap();
        assert!(ShmReader::open(path.to_str().unwrap(), 2).is_err());

        buf[magic_offset..magic_offset + 16].copy_from_slice(&SHM_MAGIC_V12);
        let slot_offset = NUM_SYMBOLS * VERSION_SIZE + (NUM_EXCHANGES + 2) * SLOT_SIZE;
        buf[slot_offset..slot_offset + 4].copy_from_slice(&2u32.to_le_bytes());
        buf[slot_offset + 4] = 1;
        buf[slot_offset + 5] = 6;
        buf[slot_offset + 6..slot_offset + 8].copy_from_slice(&1u16.to_le_bytes());
        buf[slot_offset + 8..slot_offset + 16].copy_from_slice(&999u64.to_le_bytes());
        std::fs::write(&path, &buf).unwrap();

        let mut r = ShmReader::open(path.to_str().unwrap(), 2).unwrap();
        assert_eq!(r.read_all_exchanges(1)[2].1.timestamp_ns, 0);
        std::fs::remove_file(path).unwrap();
    }

    #[cfg(not(miri))]
    #[test]
    fn concurrent_atomic_seqlock_writer_never_yields_torn_bbo() {
        const ITERATIONS: u64 = 20_000;
        const SYM: u16 = 1;
        const EXCH: usize = 2;

        let path = std::env::temp_dir().join(format!("aleph-bbo-stress-{}", uuid::Uuid::new_v4()));
        let total_len = NUM_SYMBOLS * VERSION_SIZE + 2 * NUM_EXCHANGES * SLOT_SIZE;
        let mut init_buf = vec![0u8; total_len];
        let magic_offset = NUM_SYMBOLS * VERSION_SIZE + 48;
        init_buf[magic_offset..magic_offset + 16].copy_from_slice(&SHM_MAGIC_V12);
        std::fs::write(&path, &init_buf).unwrap();

        let mut reader = ShmReader::open(path.to_str().unwrap(), 2).unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let done = Arc::new(AtomicBool::new(false));

        let writer_path = path.clone();
        let writer_barrier = Arc::clone(&barrier);
        let writer_done = Arc::clone(&done);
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

            writer_barrier.wait();
            for step in 1..=ITERATIONS {
                let bid_price = 1000.0 + (step % 500) as f64;
                let bid_size = bid_price * 2.0;
                let ask_price = bid_price + 1.0;
                let ask_size = bid_price * 3.0;
                let ts_ns = step * 10;
                let header = 1u32 | ((EXCH as u32) << 8) | ((SYM as u32) << 16);

                // SAFETY: `slot_offset` is the computed BBO slot, inside the freshly mapped file.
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
                    (*slot_ptr
                        .byte_add(FEEDER_RECEIPT_NS_OFFSET)
                        .cast::<AtomicU64>())
                    .store(ts_ns.saturating_add(5_000_000), Ordering::Release);

                    (*seq_ptr).store(prev.wrapping_add(2), Ordering::Release);
                    let ver_ptr = base_ptr
                        .add(SYM as usize * VERSION_SIZE)
                        .cast::<AtomicU64>();
                    (*ver_ptr).fetch_add(1, Ordering::Release);
                }
            }
            writer_done.store(true, Ordering::Release);
            drop(mmap);
        });

        barrier.wait();
        let validate = |msg: &ShmBboMessage| {
            if msg.timestamp_ns == 0 {
                return;
            }
            assert_eq!(msg.msg_type, 1);
            assert_eq!(msg.exchange_id, EXCH as u8);
            assert_eq!(msg.symbol_id, SYM);
            assert_eq!(msg.ask_price, msg.bid_price + 1.0);
            assert_eq!(msg.bid_size, msg.bid_price * 2.0);
            assert_eq!(msg.ask_size, msg.bid_price * 3.0);
            let step = msg.timestamp_ns / 10;
            let expected_bid = 1000.0 + (step % 500) as f64;
            assert_eq!(msg.bid_price, expected_bid);
            assert_eq!(
                msg.feeder_receipt_ns(),
                msg.timestamp_ns.saturating_add(5_000_000)
            );
        };

        while !done.load(Ordering::Acquire) {
            let slots = reader.read_all_exchanges(SYM);
            validate(&slots[EXCH].1);
        }
        writer.join().unwrap();

        let spins_before_quiescent = reader.exhausted_spins();
        let final_slots = reader.read_all_exchanges(SYM);
        let final_msg = &final_slots[EXCH].1;
        validate(final_msg);
        assert_eq!(final_msg.timestamp_ns, ITERATIONS * 10);
        assert_eq!(reader.exhausted_spins(), spins_before_quiescent);
        let _ = reader.torn_retries();

        std::fs::remove_file(path).unwrap();
    }

    fn build_aligned_bbo_buf(num_symbols: usize) -> Box<[Align64]> {
        let total_bytes = NUM_SYMBOLS * VERSION_SIZE + num_symbols * NUM_EXCHANGES * SLOT_SIZE;
        let num_chunks = total_bytes.div_ceil(SLOT_SIZE);
        let mut buf = vec![Align64::default(); num_chunks].into_boxed_slice();
        let magic_offset = NUM_SYMBOLS * VERSION_SIZE + FEEDER_RECEIPT_NS_OFFSET;
        buf[magic_offset / 64].0[magic_offset % 64..magic_offset % 64 + 16]
            .copy_from_slice(&SHM_MAGIC_V12);
        buf
    }

    fn write_aligned_bbo_slot(buf: &mut [Align64], sym: u16, exch: usize, msg: &ShmBboMessage) {
        let slot_offset =
            NUM_SYMBOLS * VERSION_SIZE + (sym as usize * NUM_EXCHANGES + exch) * SLOT_SIZE;
        let chunk = slot_offset / 64;
        // SAFETY: `ShmBboMessage` is `#[repr(C)]` and exactly 64 bytes, so the transmute preserves size.
        let raw = unsafe { std::mem::transmute::<ShmBboMessage, [u8; 64]>(*msg) };
        buf[chunk].0.copy_from_slice(&raw);
    }

    #[test]
    fn miri_aligned_slice_poll_and_bbo_offsets() {
        let mut buf = build_aligned_bbo_buf(2);
        buf[0].0[8..16].copy_from_slice(&3u64.to_ne_bytes());

        let mut msg = ShmBboMessage {
            seqlock: 4,
            msg_type: 1,
            exchange_id: 2,
            symbol_id: 1,
            timestamp_ns: 1_700_000_000_000,
            bid_price: 50_000.5,
            bid_size: 1.25,
            ask_price: 50_001.0,
            ask_size: 2.5,
            _reserved: [0; 16],
        };
        msg.set_feeder_receipt_ns(1_700_000_500_000);
        write_aligned_bbo_slot(&mut buf, 1, 2, &msg);

        // SAFETY: `buf` is owned by this test and outlives the reader.
        let mut reader = unsafe { ShmReader::from_aligned_slice(&mut buf, 2).unwrap() };
        assert_eq!(reader.try_poll(), Some(1));
        assert_eq!(reader.try_poll(), None);
        let slots = reader.read_all_exchanges(1);
        let got = slots[2].1;
        assert_eq!(got.seqlock, 4);
        assert_eq!(got.msg_type, 1);
        assert_eq!(got.exchange_id, 2);
        assert_eq!(got.symbol_id, 1);
        assert_eq!(got.timestamp_ns, 1_700_000_000_000);
        assert_eq!(got.bid_price, 50_000.5);
        assert_eq!(got.bid_size, 1.25);
        assert_eq!(got.ask_price, 50_001.0);
        assert_eq!(got.ask_size, 2.5);
        assert_eq!(got.feeder_receipt_ns(), 1_700_000_500_000);
        // `read_slot` returns `None` for unwritten (`timestamp_ns == 0`) slots and `Some` for populated slots.
        assert!(reader.read_slot(1, 0).is_none());
        assert_eq!(
            reader.read_slot(1, 2).unwrap().timestamp_ns,
            1_700_000_000_000
        );
    }

    #[test]
    fn miri_boxed_aligned_rejects_bad_magic_and_out_of_bounds() {
        let mut bad = build_aligned_bbo_buf(1);
        let magic_offset = NUM_SYMBOLS * VERSION_SIZE + FEEDER_RECEIPT_NS_OFFSET;
        bad[magic_offset / 64].0[magic_offset % 64..magic_offset % 64 + 16].fill(0);
        assert!(ShmReader::from_boxed_aligned(bad, 1).is_err());

        let short = vec![Align64::default(); 4].into_boxed_slice();
        assert!(ShmReader::from_boxed_aligned(short, 1).is_err());

        let mut reader = ShmReader::from_boxed_aligned(build_aligned_bbo_buf(1), 1).unwrap();
        assert_eq!(reader.shared_version(1), 0);
        assert_eq!(reader.read_all_exchanges(1)[0].1.timestamp_ns, 0);
    }

    #[test]
    fn miri_shared_arc_reader_is_send_sync_for_concurrent_read_slot() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<ShmReader>();

        let mut buf = build_aligned_bbo_buf(2);
        let mut msg = ShmBboMessage {
            seqlock: 8,
            msg_type: 1,
            exchange_id: 7,
            symbol_id: 1,
            timestamp_ns: 1_700_000_000_000,
            bid_price: 250.25,
            bid_size: 4.0,
            ask_price: 250.50,
            ask_size: 5.0,
            _reserved: [0; 16],
        };
        msg.set_feeder_receipt_ns(1_700_000_200_000);
        write_aligned_bbo_slot(&mut buf, 1, 7, &msg);

        let reader = std::sync::Arc::new(ShmReader::from_boxed_aligned(buf, 2).unwrap());
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let r = std::sync::Arc::clone(&reader);
                std::thread::spawn(move || {
                    for _ in 0..8 {
                        let got = r.read_slot(1, 7).expect("shared read_slot");
                        assert_eq!(got.timestamp_ns, 1_700_000_000_000);
                        assert_eq!(got.bid_price, 250.25);
                        assert_eq!(got.ask_price, 250.50);
                        assert_eq!(got.feeder_receipt_ns(), 1_700_000_200_000);
                        assert!(r.read_slot(1, 0).is_none());
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(reader.exhausted_spins(), 0);
    }

    #[cfg(not(miri))]
    #[test]
    fn concurrent_shared_arc_readers_never_yield_torn_bbo() {
        const ITERATIONS: u64 = 20_000;
        const SYM: u16 = 1;
        const EXCH: u8 = 7;
        const NUM_READERS: usize = 2;

        let path = std::env::temp_dir().join(format!("aleph-bbo-arc-{}", uuid::Uuid::new_v4()));
        let total_len = NUM_SYMBOLS * VERSION_SIZE + 2 * NUM_EXCHANGES * SLOT_SIZE;
        let mut init_buf = vec![0u8; total_len];
        let magic_offset = NUM_SYMBOLS * VERSION_SIZE + FEEDER_RECEIPT_NS_OFFSET;
        init_buf[magic_offset..magic_offset + 16].copy_from_slice(&SHM_MAGIC_V12);
        std::fs::write(&path, &init_buf).unwrap();

        let reader = Arc::new(ShmReader::open(path.to_str().unwrap(), 2).unwrap());
        let barrier = Arc::new(Barrier::new(NUM_READERS + 1));
        let done = Arc::new(AtomicBool::new(false));

        let writer_path = path.clone();
        let writer_barrier = Arc::clone(&barrier);
        let writer_done = Arc::clone(&done);
        let writer = std::thread::spawn(move || {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&writer_path)
                .unwrap();
            // SAFETY: `file` was opened read/write with `total_len` bytes.
            let mut mmap = unsafe { memmap2::MmapMut::map_mut(&file) }.unwrap();
            let base_ptr = mmap.as_mut_ptr();
            let slot_offset = NUM_SYMBOLS * VERSION_SIZE
                + (SYM as usize * NUM_EXCHANGES + EXCH as usize) * SLOT_SIZE;

            writer_barrier.wait();
            for step in 1..=ITERATIONS {
                let bid_price = 2000.0 + (step % 500) as f64;
                let ts_ns = step * 10;
                let header = 1u32 | ((EXCH as u32) << 8) | ((SYM as u32) << 16);
                // SAFETY: `slot_offset` is the 64B-aligned BBO slot inside `mmap`.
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
                        .store((bid_price * 2.0).to_bits(), Ordering::Release);
                    (*slot_ptr.byte_add(32).cast::<AtomicU64>())
                        .store((bid_price + 1.0).to_bits(), Ordering::Release);
                    (*slot_ptr.byte_add(40).cast::<AtomicU64>())
                        .store((bid_price * 3.0).to_bits(), Ordering::Release);
                    (*slot_ptr
                        .byte_add(FEEDER_RECEIPT_NS_OFFSET)
                        .cast::<AtomicU64>())
                    .store(ts_ns + 5_000_000, Ordering::Release);
                    (*seq_ptr).store(prev.wrapping_add(2), Ordering::Release);
                }
            }
            writer_done.store(true, Ordering::Release);
            drop(mmap);
        });

        let validate = |msg: &ShmBboMessage| {
            assert_eq!(
                (msg.msg_type, msg.exchange_id, msg.symbol_id),
                (1, EXCH, SYM)
            );
            assert_eq!(msg.ask_price, msg.bid_price + 1.0);
            assert_eq!(msg.bid_size, msg.bid_price * 2.0);
            assert_eq!(msg.ask_size, msg.bid_price * 3.0);
            assert_eq!(msg.feeder_receipt_ns(), msg.timestamp_ns + 5_000_000);
        };

        let handles: Vec<_> = (0..NUM_READERS)
            .map(|_| {
                let r = Arc::clone(&reader);
                let b = Arc::clone(&barrier);
                let d = Arc::clone(&done);
                std::thread::spawn(move || {
                    b.wait();
                    let mut reads = 0u64;
                    while !d.load(Ordering::Acquire) {
                        if let Some(msg) = r.read_slot(SYM, EXCH) {
                            validate(&msg);
                            reads += 1;
                        }
                    }
                    reads
                })
            })
            .collect();

        writer.join().unwrap();
        for h in handles {
            let _ = h.join().unwrap();
        }
        let final_msg = reader.read_slot(SYM, EXCH).expect("final frame");
        validate(&final_msg);
        assert_eq!(final_msg.timestamp_ns, ITERATIONS * 10);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn cooperative_seqlock_recovers_after_fast_spins_deterministically() {
        use std::cell::Cell;

        struct DelayedOddBboSlot {
            loads: Cell<u32>,
            odd_loads: u32,
        }
        impl BboSlotWords for DelayedOddBboSlot {
            fn load_seq(&self) -> u32 {
                let n = self.loads.get();
                self.loads.set(n + 1);
                if n < self.odd_loads { 1 } else { 2 }
            }
            fn load_payload(&self) -> (u32, [u64; 6]) {
                let header = 1u32 | (7u32 << 8) | (1u32 << 16);
                (
                    header.to_le(),
                    [
                        1_700_000_000_000,
                        100.5_f64.to_bits(),
                        2.0_f64.to_bits(),
                        101.0_f64.to_bits(),
                        3.0_f64.to_bits(),
                        1_700_000_005_000,
                    ],
                )
            }
        }

        #[cfg(not(miri))]
        const ODD_LOADS: u32 = crate::seqlock::FAST_SPINS + 5;
        #[cfg(miri)]
        const ODD_LOADS: u32 = 16;

        let slot = DelayedOddBboSlot {
            loads: Cell::new(0),
            odd_loads: ODD_LOADS,
        };
        let wait = SeqlockWait::new(DEFAULT_MAX_SPINS);
        #[cfg(not(miri))]
        let wait = wait.with_test_elapsed(std::time::Duration::ZERO);
        let (msg, retries, exhausted) = read_bbo_slot_seqlock(&slot, wait);
        assert!(exhausted.is_none());
        assert_eq!(retries, 0);
        assert_eq!(msg.timestamp_ns, 1_700_000_000_000);
        assert_eq!(msg.bid_price, 100.5);
        assert_eq!(msg.ask_price, 101.0);
        assert_eq!(slot.loads.get(), ODD_LOADS + 2);
    }

    #[cfg(not(miri))]
    #[test]
    fn cooperative_seqlock_recovers_from_transient_writer_pause_and_bounds_stuck_writer() {
        const SYM: u16 = 1;
        const EXCH: u8 = 7;

        let path = std::env::temp_dir().join(format!("aleph-bbo-pause-{}", uuid::Uuid::new_v4()));
        let total_len = NUM_SYMBOLS * VERSION_SIZE + 2 * NUM_EXCHANGES * SLOT_SIZE;
        let mut init_buf = vec![0u8; total_len];
        let magic_offset = NUM_SYMBOLS * VERSION_SIZE + FEEDER_RECEIPT_NS_OFFSET;
        init_buf[magic_offset..magic_offset + 16].copy_from_slice(&SHM_MAGIC_V12);
        std::fs::write(&path, &init_buf).unwrap();

        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        // SAFETY: `file` was opened read/write with `total_len` bytes.
        let mut writer_map = unsafe { memmap2::MmapMut::map_mut(&file) }.unwrap();
        let slot_offset =
            NUM_SYMBOLS * VERSION_SIZE + (SYM as usize * NUM_EXCHANGES + EXCH as usize) * SLOT_SIZE;
        let reader = ShmReader::open(path.to_str().unwrap(), 2).unwrap();

        // Retry only if the host VM preempted the writer thread beyond half of the
        // cooperative wait budget; scoped threads guarantee `writer_map` outlives the writer.
        let target_hold = std::time::Duration::from_micros(250);
        let unstalled_limit =
            std::time::Duration::from_micros(crate::seqlock::MAX_COOPERATIVE_WAIT_US / 2);
        let mut verified = None;
        for attempt in 0u32..5 {
            let odd_seq = attempt * 2 + 1;
            let even_seq = odd_seq + 1;
            // SAFETY: `slot_offset` points to the 64B-aligned BBO slot inside `writer_map`.
            let slot_ptr = unsafe {
                writer_map
                    .as_mut_ptr()
                    .add(slot_offset)
                    .cast::<ShmBboMessage>()
            };
            // SAFETY: `slot_ptr` is aligned and valid inside `writer_map`.
            unsafe {
                (*slot_ptr.cast::<AtomicU32>()).store(odd_seq, Ordering::Release);
            }
            let writer_addr = slot_ptr as usize;
            let started = Barrier::new(2);
            let (got, actual_hold) = std::thread::scope(|scope| {
                let writer = scope.spawn(|| {
                    started.wait();
                    let hold_start = std::time::Instant::now();
                    while hold_start.elapsed() < target_hold {
                        std::thread::yield_now();
                    }
                    let header = 1u32 | ((EXCH as u32) << 8) | ((SYM as u32) << 16);
                    // SAFETY: `scope` joins this thread before `writer_map` can be dropped.
                    unsafe {
                        let ptr = writer_addr as *mut ShmBboMessage;
                        (*ptr.byte_add(4).cast::<AtomicU32>())
                            .store(header.to_le(), Ordering::Release);
                        (*ptr.byte_add(8).cast::<AtomicU64>())
                            .store(1_700_000_000_000, Ordering::Release);
                        (*ptr.byte_add(16).cast::<AtomicU64>())
                            .store(100.5_f64.to_bits(), Ordering::Release);
                        (*ptr.byte_add(24).cast::<AtomicU64>())
                            .store(2.0_f64.to_bits(), Ordering::Release);
                        (*ptr.byte_add(32).cast::<AtomicU64>())
                            .store(101.0_f64.to_bits(), Ordering::Release);
                        (*ptr.byte_add(40).cast::<AtomicU64>())
                            .store(3.0_f64.to_bits(), Ordering::Release);
                        (*ptr.cast::<AtomicU32>()).store(even_seq, Ordering::Release);
                    }
                    hold_start.elapsed()
                });
                started.wait();
                let got = reader.read_slot(SYM, EXCH);
                let elapsed = writer.join().unwrap();
                (got, elapsed)
            });
            if let Some(msg) = got {
                verified = Some(msg);
                break;
            }
            assert!(
                actual_hold >= unstalled_limit,
                "cooperative backoff failed to recover from unstalled {actual_hold:?} writer pause"
            );
        }
        let got = verified.expect("cooperative backoff must recover from transient writer pause");
        assert_eq!(got.timestamp_ns, 1_700_000_000_000);
        assert_eq!(got.bid_price, 100.5);
        assert_eq!(got.ask_price, 101.0);
        let spins_before_stuck = reader.exhausted_spins();

        // Permanently stuck odd writer must still fail closed within bounded time.
        // SAFETY: `slot_offset` points inside live `writer_map`.
        unsafe {
            let slot_ptr = writer_map
                .as_mut_ptr()
                .add(slot_offset)
                .cast::<ShmBboMessage>();
            (*slot_ptr.cast::<AtomicU32>()).store(99, Ordering::Release);
        }
        let t0 = std::time::Instant::now();
        assert!(reader.read_slot(SYM, EXCH).is_none());
        let elapsed = t0.elapsed();
        assert_eq!(reader.exhausted_spins(), spins_before_stuck + 1);
        assert!(
            elapsed < std::time::Duration::from_millis(50),
            "stuck seqlock must fail closed quickly, took {elapsed:?}"
        );

        drop(writer_map);
        std::fs::remove_file(path).unwrap();
    }
}

#[cfg(loom)]
mod loom_tests {
    use super::*;

    struct AtomicBboSlot {
        seqlock: sync_atomic::AtomicU32,
        header: sync_atomic::AtomicU32,
        words: [sync_atomic::AtomicU64; 6],
    }

    impl AtomicBboSlot {
        fn new() -> Self {
            Self {
                seqlock: sync_atomic::AtomicU32::new(0),
                header: sync_atomic::AtomicU32::new(0),
                words: std::array::from_fn(|_| sync_atomic::AtomicU64::new(0)),
            }
        }

        fn write_flip(&self, step: u64, sym: u16, exch: u8) {
            let bid = 1000.0 + step as f64;
            let ts_ns = step * 10;
            let header = 1u32 | ((exch as u32) << 8) | ((sym as u32) << 16);
            let vals = [
                ts_ns,
                bid.to_bits(),
                (bid * 2.0).to_bits(),
                (bid + 1.0).to_bits(),
                (bid * 3.0).to_bits(),
                ts_ns + 5_000_000,
            ];
            let prev = self.seqlock.fetch_add(1, sync_atomic::Ordering::AcqRel);
            sync_atomic::fence(sync_atomic::Ordering::Release);
            self.header
                .store(header.to_le(), sync_atomic::Ordering::Relaxed);
            for (w, v) in self.words.iter().zip(vals) {
                w.store(v, sync_atomic::Ordering::Relaxed);
            }
            self.seqlock
                .store(prev.wrapping_add(2), sync_atomic::Ordering::Release);
        }
    }

    impl BboSlotWords for AtomicBboSlot {
        fn load_seq(&self) -> u32 {
            self.seqlock.load(sync_atomic::Ordering::Acquire)
        }
        fn load_payload(&self) -> (u32, [u64; 6]) {
            let w = self.header.load(sync_atomic::Ordering::Relaxed).to_le();
            let words = std::array::from_fn(|i| self.words[i].load(sync_atomic::Ordering::Relaxed));
            (w, words)
        }
    }

    #[test]
    fn loom_single_slot_bbo_seqlock() {
        const SYM: u16 = 1;
        const EXCH: u8 = 2;
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(2);
        builder.check(|| {
            let slot = loom::sync::Arc::new(AtomicBboSlot::new());
            let w = loom::sync::Arc::clone(&slot);
            let writer = loom::thread::spawn(move || {
                w.write_flip(1, SYM, EXCH);
                w.write_flip(2, SYM, EXCH);
            });
            let validate = |m: &ShmBboMessage| {
                if m.timestamp_ns == 0 {
                    return;
                }
                let step = m.timestamp_ns / 10;
                assert!(step == 1 || step == 2, "unexpected step {step}");
                let bid = 1000.0 + step as f64;
                assert_eq!((m.msg_type, m.exchange_id, m.symbol_id), (1, EXCH, SYM));
                assert_eq!(
                    (m.bid_price, m.bid_size, m.ask_price, m.ask_size),
                    (bid, bid * 2.0, bid + 1.0, bid * 3.0)
                );
                assert_eq!(m.feeder_receipt_ns(), m.timestamp_ns + 5_000_000);
            };
            let (msg, _, _) = read_bbo_slot_seqlock(&*slot, SeqlockWait::new(4));
            validate(&msg);
            writer.join().unwrap();
            let (final_msg, _, exhausted) = read_bbo_slot_seqlock(&*slot, SeqlockWait::new(4));
            assert!(exhausted.is_none());
            validate(&final_msg);
            assert_eq!(final_msg.timestamp_ns, 20);
        });
    }
}
