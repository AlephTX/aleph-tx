use super::*;

#[cfg(not(loom))]
mod std_tests {
    use super::*;
    #[cfg(not(miri))]
    use std::sync::atomic::{AtomicBool, fence};
    #[cfg(not(miri))]
    use std::sync::{Arc, Barrier};

    #[test]
    fn test_depth_snapshot_size() {
        assert_eq!(std::mem::size_of::<ShmDepthSnapshot>(), 256);
        assert_eq!(std::mem::size_of::<PriceLevel>(), 16);
    }

    #[test]
    fn test_slot_offset_calculation() {
        assert_eq!(ShmDepthReader::slot_offset(0, 0), 16_384);
        assert_eq!(ShmDepthReader::slot_offset(0, 1), 16_384 + 256);
        assert_eq!(
            ShmDepthReader::slot_offset(1, 0),
            16_384 + NUM_EXCHANGES * 256
        );
    }

    #[cfg(not(miri))]
    #[test]
    fn reads_producer_layout_and_rejects_out_of_bounds() {
        let mut mmap = memmap2::MmapMut::map_anon(HEADER_SIZE + NUM_EXCHANGES * SLOT_SIZE).unwrap();
        let snapshot = ShmDepthSnapshot {
            timestamp_ns: 123,
            exchange_id: 2,
            bids: [PriceLevel {
                price: 3000.0,
                size: 1.0,
            }; DEPTH_LEVELS],
            ..Default::default()
        };
        // SAFETY: `slot_offset(0, 2)` lies inside the freshly mapped region.
        unsafe {
            std::ptr::write(
                mmap.as_mut_ptr()
                    .add(ShmDepthReader::slot_offset(0, 2))
                    .cast(),
                snapshot,
            );
        }
        let mmap = mmap.make_read_only().unwrap();
        let data = mmap.as_ptr();
        let reader = ShmDepthReader::from_parts(ShmBacking::Mmap(mmap), data, 1);
        assert_eq!(reader.read_depth(0, 2).unwrap().bids[0].price, 3000.0);
        assert!(reader.read_depth(1, 2).is_none());
        assert!(reader.read_depth(0, NUM_EXCHANGES as u8).is_none());
        assert!(reader.read_depth(u16::MAX, u8::MAX).is_none());
    }

    #[cfg(not(miri))]
    #[test]
    fn open_requires_v12_depth_magic() {
        let path = std::env::temp_dir().join(format!("aleph-dep-magic-{}", uuid::Uuid::new_v4()));
        let mut buf = vec![0u8; HEADER_SIZE + NUM_EXCHANGES * SLOT_SIZE];
        std::fs::write(&path, &buf).unwrap();
        assert!(ShmDepthReader::open(path.to_str().unwrap(), 1).is_err());

        let magic_offset = HEADER_SIZE + std::mem::offset_of!(ShmDepthSnapshot, _reserved);
        buf[magic_offset..magic_offset + 16].copy_from_slice(b"ALEPHTX_DEP_V07\0");
        std::fs::write(&path, &buf).unwrap();
        assert!(ShmDepthReader::open(path.to_str().unwrap(), 1).is_err());

        buf[magic_offset..magic_offset + 16].copy_from_slice(&DEPTH_MAGIC_V12);
        std::fs::write(&path, &buf).unwrap();
        assert!(ShmDepthReader::open(path.to_str().unwrap(), 1).is_ok());
        std::fs::remove_file(path).unwrap();
    }

    #[cfg(not(miri))]
    #[test]
    fn concurrent_atomic_seqlock_writer_never_yields_torn_depth_levels() {
        const ITERATIONS: u64 = 20_000;
        const SYM: u16 = 1;
        const EXCH: u8 = 2;
        const NUM_READERS: usize = 2;

        let path = std::env::temp_dir().join(format!("aleph-dep-stress-{}", uuid::Uuid::new_v4()));
        let total_len = HEADER_SIZE + 2 * NUM_EXCHANGES * SLOT_SIZE;
        let mut init_buf = vec![0u8; total_len];
        let magic_offset = HEADER_SIZE + std::mem::offset_of!(ShmDepthSnapshot, _reserved);
        init_buf[magic_offset..magic_offset + 16].copy_from_slice(&DEPTH_MAGIC_V12);
        std::fs::write(&path, &init_buf).unwrap();

        let reader = Arc::new(ShmDepthReader::open(path.to_str().unwrap(), 2).unwrap());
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
            // SAFETY: `file` was opened read/write, so mapping it mutable is valid.
            let mut mmap = unsafe { memmap2::MmapMut::map_mut(&file) }.unwrap();
            let base_ptr = mmap.as_mut_ptr();
            let slot_offset = ShmDepthReader::slot_offset(SYM, EXCH);

            writer_barrier.wait();
            for step in 1..=ITERATIONS {
                let active = if step.is_multiple_of(4) {
                    ((step as usize / 4) % DEPTH_LEVELS) + 1
                } else {
                    DEPTH_LEVELS
                };
                let base = 3000.0 + (step % 500) as f64;
                let ts_ns = step * 10;
                let header = (EXCH as u32) | ((SYM as u32) << 16);

                // SAFETY: `slot_offset` addresses the depth slot inside the mapped file.
                unsafe {
                    let slot_ptr = base_ptr.add(slot_offset).cast::<ShmDepthSnapshot>();
                    let seq_ptr = slot_ptr.cast::<AtomicU32>();
                    let prev = (*seq_ptr).fetch_add(1, Ordering::AcqRel);
                    fence(Ordering::Release);

                    (*slot_ptr.byte_add(4).cast::<AtomicU32>())
                        .store(header.to_le(), Ordering::Release);
                    (*slot_ptr.byte_add(8).cast::<AtomicU64>()).store(0, Ordering::Release);
                    (*slot_ptr.byte_add(16).cast::<AtomicU64>()).store(ts_ns, Ordering::Release);

                    for lvl in 0..DEPTH_LEVELS {
                        let (bid_px, bid_sz, ask_px, ask_sz) = if lvl < active {
                            (
                                base - lvl as f64,
                                base * 2.0 + (lvl + 1) as f64,
                                base + 1.0 + lvl as f64,
                                base * 3.0 + (lvl + 1) as f64,
                            )
                        } else {
                            (0.0, 0.0, 0.0, 0.0)
                        };
                        let bid_off = 24 + lvl * 16;
                        let ask_off = 104 + lvl * 16;
                        (*slot_ptr.byte_add(bid_off).cast::<AtomicU64>())
                            .store(bid_px.to_bits(), Ordering::Release);
                        (*slot_ptr.byte_add(bid_off + 8).cast::<AtomicU64>())
                            .store(bid_sz.to_bits(), Ordering::Release);
                        (*slot_ptr.byte_add(ask_off).cast::<AtomicU64>())
                            .store(ask_px.to_bits(), Ordering::Release);
                        (*slot_ptr.byte_add(ask_off + 8).cast::<AtomicU64>())
                            .store(ask_sz.to_bits(), Ordering::Release);
                    }

                    (*seq_ptr).store(prev.wrapping_add(2), Ordering::Release);
                    let ver_ptr = base_ptr.add(SYM as usize * 8).cast::<AtomicU64>();
                    (*ver_ptr).fetch_add(1, Ordering::Release);
                }
            }
            writer_done.store(true, Ordering::Release);
            drop(mmap);
        });

        let validate = |snap: &ShmDepthSnapshot| {
            assert_eq!(snap.exchange_id, EXCH);
            assert_eq!(snap.symbol_id, SYM);
            assert_ne!(snap.timestamp_ns, 0);
            assert_eq!(snap.timestamp_ns % 10, 0);
            let step = snap.timestamp_ns / 10;
            let active = if step.is_multiple_of(4) {
                ((step as usize / 4) % DEPTH_LEVELS) + 1
            } else {
                DEPTH_LEVELS
            };
            let base = 3000.0 + (step % 500) as f64;
            for lvl in 0..DEPTH_LEVELS {
                let (want_bid_px, want_bid_sz, want_ask_px, want_ask_sz) = if lvl < active {
                    (
                        base - lvl as f64,
                        base * 2.0 + (lvl + 1) as f64,
                        base + 1.0 + lvl as f64,
                        base * 3.0 + (lvl + 1) as f64,
                    )
                } else {
                    (0.0, 0.0, 0.0, 0.0)
                };
                assert_eq!(snap.bids[lvl].price, want_bid_px);
                assert_eq!(snap.bids[lvl].size, want_bid_sz);
                assert_eq!(snap.asks[lvl].price, want_ask_px);
                assert_eq!(snap.asks[lvl].size, want_ask_sz);
            }
        };

        let mut reader_handles = Vec::with_capacity(NUM_READERS);
        for _ in 0..NUM_READERS {
            let r = Arc::clone(&reader);
            let b = Arc::clone(&barrier);
            let d = Arc::clone(&done);
            reader_handles.push(std::thread::spawn(move || {
                b.wait();
                let mut valid_reads = 0u64;
                while !d.load(Ordering::Acquire) {
                    if let Some(snap) = r.read_depth(SYM, EXCH) {
                        validate(&snap);
                        valid_reads += 1;
                    }
                }
                valid_reads
            }));
        }

        writer.join().unwrap();
        let mut total_valid_reads = 0u64;
        for handle in reader_handles {
            total_valid_reads += handle.join().unwrap();
        }

        let spins_before_quiescent = reader.exhausted_spins();
        let final_snap = reader.read_depth(SYM, EXCH).unwrap();
        validate(&final_snap);
        assert_eq!(final_snap.timestamp_ns, ITERATIONS * 10);
        assert_eq!(reader.exhausted_spins(), spins_before_quiescent);
        let _ = (total_valid_reads, reader.torn_retries());

        std::fs::remove_file(path).unwrap();
    }

    fn build_aligned_depth_buf(num_symbols: usize) -> Box<[Align64]> {
        let total_bytes = HEADER_SIZE + num_symbols * NUM_EXCHANGES * SLOT_SIZE;
        let mut buf = vec![Align64::default(); total_bytes.div_ceil(64)].into_boxed_slice();
        let magic_offset = HEADER_SIZE + std::mem::offset_of!(ShmDepthSnapshot, _reserved);
        for (i, &b) in DEPTH_MAGIC_V12.iter().enumerate() {
            let pos = magic_offset + i;
            buf[pos / 64].0[pos % 64] = b;
        }
        buf
    }

    fn write_aligned_depth_slot(buf: &mut [Align64], sym: u16, exch: u8, snap: &ShmDepthSnapshot) {
        let chunk = ShmDepthReader::slot_offset(sym, exch) / 64;
        // Buffer starts zero-initialized (`Align64::default()`); write each field cleanly so
        // implicit struct padding (offsets 5..6 and 9..16) stays initialized zero for Miri.
        let base = &mut buf[chunk..chunk + 4];
        let mut write_bytes = |off: usize, bytes: &[u8]| {
            for (k, &b) in bytes.iter().enumerate() {
                let pos = off + k;
                base[pos / 64].0[pos % 64] = b;
            }
        };
        write_bytes(0, &snap.seqlock.to_ne_bytes());
        write_bytes(4, &[snap.exchange_id]);
        write_bytes(6, &snap.symbol_id.to_ne_bytes());
        write_bytes(16, &snap.timestamp_ns.to_ne_bytes());
        for (i, lvl) in snap.bids.iter().chain(snap.asks.iter()).enumerate() {
            let off = 24 + i * 16;
            write_bytes(off, &lvl.price.to_bits().to_ne_bytes());
            write_bytes(off + 8, &lvl.size.to_bits().to_ne_bytes());
        }
    }

    #[test]
    fn miri_aligned_slice_depth_and_offsets() {
        let mut buf = build_aligned_depth_buf(2);
        let mut bids = [PriceLevel::default(); DEPTH_LEVELS];
        let mut asks = [PriceLevel::default(); DEPTH_LEVELS];
        for i in 0..DEPTH_LEVELS {
            bids[i] = PriceLevel {
                price: 3000.0 - i as f64,
                size: 1.5 + i as f64,
            };
            asks[i] = PriceLevel {
                price: 3001.0 + i as f64,
                size: 2.5 + i as f64,
            };
        }
        let snap = ShmDepthSnapshot {
            seqlock: 6,
            exchange_id: 2,
            symbol_id: 1,
            _padding1: 0,
            timestamp_ns: 999_000,
            bids,
            asks,
            _reserved: [0; 72],
        };
        write_aligned_depth_slot(&mut buf, 1, 2, &snap);

        // SAFETY: `buf` is owned by this test and outlives the reader.
        let reader = unsafe { ShmDepthReader::from_aligned_slice(&mut buf, 2).unwrap() };
        let got = reader.read_depth(1, 2).unwrap();
        assert_eq!((got.seqlock, got.exchange_id, got.symbol_id), (6, 2, 1));
        assert_eq!(got.timestamp_ns, 999_000);
        for i in 0..DEPTH_LEVELS {
            assert_eq!(got.bids[i].price, bids[i].price);
            assert_eq!(got.bids[i].size, bids[i].size);
            assert_eq!(got.asks[i].price, asks[i].price);
            assert_eq!(got.asks[i].size, asks[i].size);
        }
        assert!(reader.read_depth(2, 2).is_none());
        assert!(reader.read_depth(0, NUM_EXCHANGES as u8).is_none());
    }

    #[test]
    fn miri_boxed_aligned_depth_validation() {
        let mut bad = build_aligned_depth_buf(1);
        let magic_offset = HEADER_SIZE + std::mem::offset_of!(ShmDepthSnapshot, _reserved);
        for i in 0..16 {
            let pos = magic_offset + i;
            bad[pos / 64].0[pos % 64] = 0;
        }
        assert!(ShmDepthReader::from_boxed_aligned(bad, 1).is_err());

        let short = vec![Align64::default(); 8].into_boxed_slice();
        assert!(ShmDepthReader::from_boxed_aligned(short, 1).is_err());

        let reader = ShmDepthReader::from_boxed_aligned(build_aligned_depth_buf(1), 1).unwrap();
        assert!(reader.read_depth(0, 0).is_none());
    }

    #[test]
    fn miri_shared_arc_depth_reader_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<ShmDepthReader>();

        let mut buf = build_aligned_depth_buf(2);
        let snap = ShmDepthSnapshot {
            seqlock: 4,
            exchange_id: 7,
            symbol_id: 1,
            _padding1: 0,
            timestamp_ns: 999_000,
            bids: [PriceLevel {
                price: 100.0,
                size: 2.0,
            }; DEPTH_LEVELS],
            asks: [PriceLevel {
                price: 100.5,
                size: 3.0,
            }; DEPTH_LEVELS],
            _reserved: [0; 72],
        };
        write_aligned_depth_slot(&mut buf, 1, 7, &snap);

        let reader = std::sync::Arc::new(ShmDepthReader::from_boxed_aligned(buf, 2).unwrap());
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let r = std::sync::Arc::clone(&reader);
                std::thread::spawn(move || {
                    for _ in 0..8 {
                        let got = r.read_slot(1, 7).expect("shared depth read_slot");
                        assert_eq!(got.timestamp_ns, 999_000);
                        assert_eq!(got.bids[0].price, 100.0);
                        assert_eq!(got.asks[0].price, 100.5);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(reader.exhausted_spins(), 0);
    }

    #[test]
    fn cooperative_depth_seqlock_recovers_after_fast_spins_deterministically() {
        use std::cell::Cell;

        struct DelayedOddDepthSlot {
            loads: Cell<u32>,
            odd_loads: u32,
        }
        impl DepthSlotWords for DelayedOddDepthSlot {
            fn load_seq(&self) -> u32 {
                let n = self.loads.get();
                self.loads.set(n + 1);
                if n < self.odd_loads { 1 } else { 2 }
            }
            fn load_payload(&self) -> (u32, u64, [u64; DEPTH_LEVELS * 4]) {
                let header = 7u32 | (1u32 << 16);
                let mut words = [0u64; DEPTH_LEVELS * 4];
                words[0] = 200.5_f64.to_bits();
                words[1] = 4.0_f64.to_bits();
                words[DEPTH_LEVELS * 2] = 201.0_f64.to_bits();
                words[DEPTH_LEVELS * 2 + 1] = 5.0_f64.to_bits();
                (header.to_le(), 1_700_000_000_000, words)
            }
        }

        #[cfg(not(miri))]
        const ODD_LOADS: u32 = crate::seqlock::FAST_SPINS + 5;
        #[cfg(miri)]
        const ODD_LOADS: u32 = 16;

        let slot = DelayedOddDepthSlot {
            loads: Cell::new(0),
            odd_loads: ODD_LOADS,
        };
        let wait = SeqlockWait::new(DEFAULT_MAX_SPINS);
        #[cfg(not(miri))]
        let wait = wait.with_test_elapsed(std::time::Duration::ZERO);
        let (snap, retries, exhausted) = read_depth_slot_seqlock(&slot, 1, 7, wait);
        assert!(!exhausted);
        assert_eq!(retries, 0);
        let snap = snap.expect("depth snapshot must recover after odd spins");
        assert_eq!(snap.timestamp_ns, 1_700_000_000_000);
        assert_eq!(snap.bids[0].price, 200.5);
        assert_eq!(snap.asks[0].price, 201.0);
        assert_eq!(slot.loads.get(), ODD_LOADS + 2);
    }

    #[cfg(not(miri))]
    #[test]
    fn cooperative_depth_seqlock_recovers_from_transient_writer_pause_and_bounds_stuck_writer() {
        const SYM: u16 = 1;
        const EXCH: u8 = 7;

        let path = std::env::temp_dir().join(format!("aleph-dep-pause-{}", uuid::Uuid::new_v4()));
        let total_len = HEADER_SIZE + 2 * NUM_EXCHANGES * SLOT_SIZE;
        let mut init_buf = vec![0u8; total_len];
        let magic_offset = HEADER_SIZE + std::mem::offset_of!(ShmDepthSnapshot, _reserved);
        init_buf[magic_offset..magic_offset + 16].copy_from_slice(&DEPTH_MAGIC_V12);
        std::fs::write(&path, &init_buf).unwrap();

        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        // SAFETY: `file` was opened read/write with `total_len` bytes.
        let mut writer_map = unsafe { memmap2::MmapMut::map_mut(&file) }.unwrap();
        let slot_offset = ShmDepthReader::slot_offset(SYM, EXCH);
        let reader = ShmDepthReader::open(path.to_str().unwrap(), 2).unwrap();

        let target_hold = std::time::Duration::from_micros(250);
        let unstalled_limit =
            std::time::Duration::from_micros(crate::seqlock::MAX_COOPERATIVE_WAIT_US / 2);
        let mut verified = None;
        for attempt in 0u32..5 {
            let odd_seq = attempt * 2 + 1;
            let even_seq = odd_seq + 1;
            // SAFETY: `slot_offset` points to the 256B-aligned depth slot inside `writer_map`.
            let slot_ptr = unsafe {
                writer_map
                    .as_mut_ptr()
                    .add(slot_offset)
                    .cast::<ShmDepthSnapshot>()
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
                    let header = (EXCH as u32) | ((SYM as u32) << 16);
                    // SAFETY: `scope` joins this thread before `writer_map` can be dropped.
                    unsafe {
                        let ptr = writer_addr as *mut ShmDepthSnapshot;
                        (*ptr.byte_add(4).cast::<AtomicU32>())
                            .store(header.to_le(), Ordering::Release);
                        (*ptr.byte_add(16).cast::<AtomicU64>())
                            .store(1_700_000_000_000, Ordering::Release);
                        (*ptr.byte_add(24).cast::<AtomicU64>())
                            .store(200.5_f64.to_bits(), Ordering::Release);
                        (*ptr.byte_add(32).cast::<AtomicU64>())
                            .store(4.0_f64.to_bits(), Ordering::Release);
                        (*ptr.byte_add(104).cast::<AtomicU64>())
                            .store(201.0_f64.to_bits(), Ordering::Release);
                        (*ptr.byte_add(112).cast::<AtomicU64>())
                            .store(5.0_f64.to_bits(), Ordering::Release);
                        (*ptr.cast::<AtomicU32>()).store(even_seq, Ordering::Release);
                    }
                    hold_start.elapsed()
                });
                started.wait();
                let got = reader.read_depth(SYM, EXCH);
                let elapsed = writer.join().unwrap();
                (got, elapsed)
            });
            if let Some(snap) = got {
                verified = Some(snap);
                break;
            }
            assert!(
                actual_hold >= unstalled_limit,
                "cooperative depth backoff failed to recover from unstalled {actual_hold:?} writer pause"
            );
        }
        let got =
            verified.expect("cooperative backoff must recover depth from transient writer pause");
        assert_eq!(got.timestamp_ns, 1_700_000_000_000);
        assert_eq!(got.bids[0].price, 200.5);
        assert_eq!(got.asks[0].price, 201.0);
        let spins_before_stuck = reader.exhausted_spins();

        // Permanently stuck odd writer must still fail closed within bounded time.
        // SAFETY: `slot_offset` points inside live `writer_map`.
        unsafe {
            let slot_ptr = writer_map
                .as_mut_ptr()
                .add(slot_offset)
                .cast::<ShmDepthSnapshot>();
            (*slot_ptr.cast::<AtomicU32>()).store(99, Ordering::Release);
        }
        let t0 = std::time::Instant::now();
        assert!(reader.read_depth(SYM, EXCH).is_none());
        let elapsed = t0.elapsed();
        assert_eq!(reader.exhausted_spins(), spins_before_stuck + 1);
        assert!(
            elapsed < std::time::Duration::from_millis(50),
            "stuck depth seqlock must fail closed quickly, took {elapsed:?}"
        );

        drop(writer_map);
        std::fs::remove_file(path).unwrap();
    }
}

#[cfg(loom)]
mod loom_tests {
    use super::*;

    struct AtomicDepthSlot {
        seqlock: sync_atomic::AtomicU32,
        header: sync_atomic::AtomicU32,
        timestamp_ns: sync_atomic::AtomicU64,
        first_bid_px: sync_atomic::AtomicU64,
        last_ask_sz: sync_atomic::AtomicU64,
    }

    impl AtomicDepthSlot {
        fn new() -> Self {
            Self {
                seqlock: sync_atomic::AtomicU32::new(0),
                header: sync_atomic::AtomicU32::new(0),
                timestamp_ns: sync_atomic::AtomicU64::new(0),
                first_bid_px: sync_atomic::AtomicU64::new(0),
                last_ask_sz: sync_atomic::AtomicU64::new(0),
            }
        }

        fn write_flip(&self, step: u64, sym: u16, exch: u8) {
            let base = 3000.0 + step as f64;
            let header = (exch as u32) | ((sym as u32) << 16);
            let prev = self.seqlock.fetch_add(1, sync_atomic::Ordering::AcqRel);
            sync_atomic::fence(sync_atomic::Ordering::Release);
            self.header
                .store(header.to_le(), sync_atomic::Ordering::Relaxed);
            self.timestamp_ns
                .store(step * 10, sync_atomic::Ordering::Relaxed);
            self.first_bid_px
                .store(base.to_bits(), sync_atomic::Ordering::Relaxed);
            self.last_ask_sz
                .store((base * 3.0 + 5.0).to_bits(), sync_atomic::Ordering::Relaxed);
            self.seqlock
                .store(prev.wrapping_add(2), sync_atomic::Ordering::Release);
        }
    }

    impl DepthSlotWords for AtomicDepthSlot {
        fn load_seq(&self) -> u32 {
            self.seqlock.load(sync_atomic::Ordering::Acquire)
        }
        fn load_payload(&self) -> (u32, u64, [u64; DEPTH_LEVELS * 4]) {
            let h = self.header.load(sync_atomic::Ordering::Relaxed).to_le();
            let ts = self.timestamp_ns.load(sync_atomic::Ordering::Relaxed);
            let mut words = [0u64; DEPTH_LEVELS * 4];
            words[0] = self.first_bid_px.load(sync_atomic::Ordering::Relaxed);
            words[DEPTH_LEVELS * 4 - 1] = self.last_ask_sz.load(sync_atomic::Ordering::Relaxed);
            (h, ts, words)
        }
    }

    #[test]
    fn loom_single_slot_depth_seqlock() {
        const SYM: u16 = 1;
        const EXCH: u8 = 2;
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(2);
        builder.check(|| {
            let slot = loom::sync::Arc::new(AtomicDepthSlot::new());
            let w = loom::sync::Arc::clone(&slot);
            let writer = loom::thread::spawn(move || {
                w.write_flip(1, SYM, EXCH);
                w.write_flip(2, SYM, EXCH);
            });
            let validate = |snap: &ShmDepthSnapshot| {
                assert_eq!((snap.exchange_id, snap.symbol_id), (EXCH, SYM));
                let step = snap.timestamp_ns / 10;
                assert!(step == 1 || step == 2, "unexpected step {step}");
                let base = 3000.0 + step as f64;
                assert_eq!(snap.bids[0].price, base);
                assert_eq!(snap.asks[DEPTH_LEVELS - 1].size, base * 3.0 + 5.0);
            };
            if let (Some(snap), _, _) =
                read_depth_slot_seqlock(&*slot, SYM, EXCH, SeqlockWait::new(2))
            {
                validate(&snap);
            }
            writer.join().unwrap();
            let (final_snap, _, exhausted) =
                read_depth_slot_seqlock(&*slot, SYM, EXCH, SeqlockWait::new(2));
            assert!(!exhausted);
            let final_snap = final_snap.unwrap();
            validate(&final_snap);
            assert_eq!(final_snap.timestamp_ns, 20);
        });
    }
}
