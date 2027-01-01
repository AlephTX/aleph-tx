use super::*;

#[cfg(not(loom))]
mod std_tests {
    use super::*;
    use aleph_abi::OrderCreatedV2Params;
    #[cfg(not(miri))]
    use aleph_abi::{FeeSource, OrderFilledV1Params, OrderFilledV2Params};

    #[cfg(not(miri))]
    fn ring_v2(index: u64, generation: u64, event: ShmPrivateEventV2) -> ShmEventReaderV2 {
        let mut map = memmap2::MmapMut::map_anon(V2_TOTAL_SIZE).unwrap();
        map[0..8].copy_from_slice(&index.to_ne_bytes());
        map[8..16].copy_from_slice(&generation.to_ne_bytes());
        let slot = event.sequence as usize % V2_RING_BUFFER_SLOTS as usize;
        // SAFETY: the computed slot offset lies inside the freshly mapped region.
        unsafe {
            std::ptr::write(
                map.as_mut_ptr()
                    .add(V2_HEADER_SIZE + slot * V2_EVENT_SIZE)
                    .cast(),
                event,
            );
        }
        let mmap = map.make_read_only().unwrap();
        let data = mmap.as_ptr();
        ShmEventReaderV2 {
            _backing: ShmBacking::Mmap(mmap),
            data,
            local_read_idx: 0,
            local_epoch: 0,
            integrity_lost: false,
        }
    }

    #[cfg(not(miri))]
    #[test]
    fn v2_reads_zero_based_first_event_once() {
        let event = ShmPrivateEventV2::order_created_with(OrderCreatedV2Params {
            sequence: 0,
            exchange_id: 2,
            symbol_id: 1,
            exchange_order_id: 5,
            client_order_id: 7,
            order_index: 5,
            price: 100.0,
            size: 0.1,
            is_ask: false,
            timestamp_ns: 0,
        });
        let mut reader = ring_v2(1, 2, event);
        assert_eq!(reader.try_read().unwrap().client_order_id, 7);
        assert_eq!(reader.local_read_idx(), 1);
        assert!(reader.try_read().is_none());
    }

    #[cfg(not(miri))]
    #[test]
    fn v2_does_not_consume_while_writer_is_overwriting() {
        let event = ShmPrivateEventV2::order_created_with(OrderCreatedV2Params {
            sequence: 0,
            exchange_id: 2,
            symbol_id: 1,
            exchange_order_id: 5,
            client_order_id: 7,
            order_index: 5,
            price: 100.0,
            size: 0.1,
            is_ask: false,
            timestamp_ns: 0,
        });
        let mut reader = ring_v2(1, 3, event);
        assert!(reader.try_read().is_none());
        assert_eq!(reader.local_read_idx(), 0);
    }

    #[cfg(not(miri))]
    #[test]
    fn v2_overflow_reads_oldest_surviving_slot() {
        let event = ShmPrivateEventV2::order_created_with(OrderCreatedV2Params {
            sequence: 5,
            exchange_id: 2,
            symbol_id: 1,
            exchange_order_id: 5,
            client_order_id: 7,
            order_index: 5,
            price: 100.0,
            size: 0.1,
            is_ask: false,
            timestamp_ns: 0,
        });
        let mut reader = ring_v2(V2_RING_BUFFER_SLOTS + 5, 10, event);
        assert_eq!(reader.try_read().unwrap().sequence, 5);
        assert_eq!(reader.local_read_idx(), 6);
        assert!(reader.take_integrity_loss());
        assert!(!reader.take_integrity_loss());
    }

    #[cfg(not(miri))]
    #[test]
    fn v2_rejects_mismatched_slot_sequence() {
        let event = ShmPrivateEventV2::order_created_with(OrderCreatedV2Params {
            sequence: V2_RING_BUFFER_SLOTS,
            exchange_id: 2,
            symbol_id: 1,
            exchange_order_id: 5,
            client_order_id: 7,
            order_index: 5,
            price: 100.0,
            size: 0.1,
            is_ask: false,
            timestamp_ns: 0,
        });
        let mut reader = ring_v2(1, 2, event);
        assert!(reader.try_read().is_none());
        assert_eq!(reader.local_read_idx(), 0);
    }

    #[cfg(not(miri))]
    #[test]
    fn producer_index_regression_is_reported() {
        let mut reader = ring_v2(1, 2, ShmPrivateEventV2::default());
        reader.local_read_idx = 100;
        assert!(reader.try_read().is_none());
        assert!(reader.take_integrity_loss());
    }

    #[cfg(not(miri))]
    #[test]
    fn v1_uses_the_same_generation_protocol() {
        let mut map = memmap2::MmapMut::map_anon(V1_TOTAL_SIZE).unwrap();
        map[0..8].copy_from_slice(&1u64.to_ne_bytes());
        map[8..16].copy_from_slice(&2u64.to_ne_bytes());
        let event = ShmPrivateEvent::order_created(0, 2, 1, 5, 0.1, false);
        // SAFETY: the V1 header offset lies inside the freshly mapped region.
        unsafe {
            std::ptr::write(map.as_mut_ptr().add(V1_HEADER_SIZE).cast(), event);
        }
        let mmap = map.make_read_only().unwrap();
        let data = mmap.as_ptr();
        let mut reader = ShmEventReader {
            _backing: ShmBacking::Mmap(mmap),
            data,
            local_read_idx: 0,
            integrity_lost: false,
        };
        assert_eq!(reader.try_read().unwrap().order_id, 5);
        assert!(reader.try_read().is_none());
    }

    #[cfg(not(miri))]
    #[test]
    fn v2_producer_epoch_change_reports_integrity_loss() {
        let mut map = memmap2::MmapMut::map_anon(V2_TOTAL_SIZE).unwrap();
        map[0..8].copy_from_slice(&1u64.to_ne_bytes());
        map[8..16].copy_from_slice(&2u64.to_ne_bytes());
        map[16..24].copy_from_slice(&1u64.to_ne_bytes());
        let event = ShmPrivateEventV2::order_created_with(OrderCreatedV2Params {
            sequence: 0,
            exchange_id: 2,
            symbol_id: 1,
            exchange_order_id: 5,
            client_order_id: 7,
            order_index: 5,
            price: 100.0,
            size: 0.1,
            is_ask: false,
            timestamp_ns: 0,
        });
        // SAFETY: the V2 header offset lies inside the freshly mapped region.
        unsafe {
            std::ptr::write(map.as_mut_ptr().add(V2_HEADER_SIZE).cast(), event);
        }
        let mmap = map.make_read_only().unwrap();
        let data = mmap.as_ptr();
        let mut reader = ShmEventReaderV2 {
            _backing: ShmBacking::Mmap(mmap),
            data,
            local_read_idx: 0,
            local_epoch: 0,
            integrity_lost: false,
        };
        assert_eq!(reader.try_read().unwrap().client_order_id, 7);
        assert!(reader.take_integrity_loss());
        assert!(!reader.take_integrity_loss());
    }

    #[cfg(not(miri))]
    #[test]
    fn v2_open_at_tail_rejects_unpublished_write_index() {
        let path = std::env::temp_dir().join(format!("aleph_shm_tail_{}", uuid::Uuid::new_v4()));
        let mut raw = vec![0u8; V2_TOTAL_SIZE];
        raw[0..8].copy_from_slice(&7u64.to_ne_bytes());
        raw[8..16].copy_from_slice(&13u64.to_ne_bytes());
        raw[16..24].copy_from_slice(&4u64.to_ne_bytes());
        std::fs::write(&path, raw).unwrap();
        let opened = ShmEventReaderV2::open_at_tail(&path);
        std::fs::remove_file(&path).unwrap();
        assert!(
            matches!(opened, Err(ShmError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock)
        );
    }

    #[cfg(not(miri))]
    #[test]
    fn v2_tail_seek_retains_cursor_on_exhaustion_and_flags_restart() {
        let mut reader = ring_v2(7, 13, ShmPrivateEventV2::default());
        reader.local_read_idx = 5;
        reader.local_epoch = 1;
        reader.skip_to_end();
        assert_eq!((reader.local_read_idx(), reader.local_epoch), (5, 1));
        assert!(reader.take_integrity_loss());

        let mut reader = ring_v2(7, 14, ShmPrivateEventV2::default());
        reader.local_epoch = 1;
        reader.skip_to_end();
        assert_eq!((reader.local_read_idx(), reader.local_epoch), (7, 0));
        assert!(reader.take_integrity_loss());
        reader.skip_to_end();
        assert!(!reader.take_integrity_loss());
        reader.local_read_idx = 8;
        reader.skip_to_end();
        assert!(reader.take_integrity_loss());
    }

    #[cfg(not(miri))]
    #[test]
    fn v2_epoch_reset_during_contention_retains_first_surviving_event() {
        // Two snapshots of the same replacement ring before and after
        // publication. The old reader was far ahead of its reset index.
        let publishing = ring_v2(1, 1, ShmPrivateEventV2::default());
        let published = ring_v2(1, 2, ShmPrivateEventV2::default());
        let (mut idx, mut epoch, mut lost) = (100, 1, false);
        let mut read = |reader: &ShmEventReaderV2| {
            let event = try_read_v2_ring(
                &RawV2Ring(reader.data),
                V2_RING_BUFFER_SLOTS,
                64,
                &mut idx,
                &mut epoch,
                &mut lost,
            );
            (event.map(|e| e.sequence), idx, std::mem::take(&mut lost))
        };
        assert_eq!(read(&publishing), (None, 100, true));
        assert_eq!(read(&published), (None, 0, true));
        assert_eq!(read(&published), (Some(0), 1, false));
        assert_eq!(read(&published), (None, 1, false));
    }

    #[test]
    fn v2_index_regression_and_idle_polls_revalidate_the_epoch() {
        // The writer restarts after the first epoch read but before the
        // cursor check. A poll with no readable slot still needs validation.
        struct Restart(std::cell::Cell<u64>);
        impl V2RingAccess for Restart {
            fn load_producer_epoch(&self) -> u64 {
                self.0.replace(2)
            }
            fn load_generation(&self) -> u64 {
                2
            }
            fn load_write_idx(&self) -> u64 {
                1
            }
            fn load_slot_words(&self, _: usize) -> [u64; 16] {
                panic!("no readable slot at the old cursor")
            }
        }
        for (mut idx, expected) in [(1, 1), (100, 0)] {
            let (mut epoch, mut lost) = (1, false);
            let ring = Restart(std::cell::Cell::new(1));
            assert!(
                try_read_v2_ring(
                    &ring,
                    V2_RING_BUFFER_SLOTS,
                    2,
                    &mut idx,
                    &mut epoch,
                    &mut lost
                )
                .is_none()
            );
            assert_eq!((idx, epoch, lost), (expected, 2, true));
        }
    }

    #[cfg(not(miri))]
    #[test]
    fn v2_open_at_tail_skips_preexisting_events_without_integrity_loss() {
        let dir = std::env::temp_dir().join(format!(
            "aleph_shm_tail_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("aleph-events-v2");
        let mut raw = vec![0u8; V2_TOTAL_SIZE];
        raw[0..8].copy_from_slice(&2u64.to_ne_bytes());
        raw[8..16].copy_from_slice(&4u64.to_ne_bytes());
        raw[16..24].copy_from_slice(&9u64.to_ne_bytes());
        std::fs::write(&path, &raw).unwrap();

        let mut reader = ShmEventReaderV2::open_at_tail(&path).unwrap();
        assert_eq!(reader.local_read_idx(), 2);
        assert!(reader.try_read().is_none());
        assert!(!reader.take_integrity_loss());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(miri))]
    #[test]
    fn v2_epoch_reset_with_index_regression_recovers_after_integrity_signal() {
        let mut map = memmap2::MmapMut::map_anon(V2_TOTAL_SIZE).unwrap();
        map[0..8].copy_from_slice(&1u64.to_ne_bytes());
        map[8..16].copy_from_slice(&2u64.to_ne_bytes());
        map[16..24].copy_from_slice(&2u64.to_ne_bytes());
        let event = ShmPrivateEventV2::order_created_with(OrderCreatedV2Params {
            sequence: 0,
            exchange_id: 2,
            symbol_id: 1,
            exchange_order_id: 55,
            client_order_id: 77,
            order_index: 55,
            price: 101.0,
            size: 0.25,
            is_ask: true,
            timestamp_ns: 1_000,
        });
        // SAFETY: slot 0 lies inside the freshly mapped region.
        unsafe {
            std::ptr::write(map.as_mut_ptr().add(V2_HEADER_SIZE).cast(), event);
        }
        let mmap = map.make_read_only().unwrap();
        let data = mmap.as_ptr();
        let mut reader = ShmEventReaderV2 {
            _backing: ShmBacking::Mmap(mmap),
            data,
            local_read_idx: 100,
            local_epoch: 1,
            integrity_lost: false,
        };
        assert!(reader.try_read().is_none());
        assert!(reader.take_integrity_loss());
        assert_eq!(reader.local_read_idx(), 0);
        let recovered = reader
            .try_read()
            .expect("reader must resume after epoch reset");
        assert_eq!(recovered.sequence, 0);
        assert_eq!(recovered.client_order_id, 77);
        assert!(!reader.take_integrity_loss());
        assert_eq!(reader.local_read_idx(), 1);
    }

    #[cfg(not(miri))]
    #[test]
    fn v2_and_v1_atomic_slot_loads_preserve_all_fields() {
        let v1_orig = ShmPrivateEvent::order_filled(OrderFilledV1Params {
            sequence: 9,
            exchange_id: 2,
            symbol_id: 1,
            order_id: 42,
            fill_price: 123.45,
            fill_size: 0.25,
            remaining_size: 0.75,
            fee_paid: 0.003,
            is_ask: true,
        });
        let mut v1_map = memmap2::MmapMut::map_anon(V1_TOTAL_SIZE).unwrap();
        v1_map[0..8].copy_from_slice(&10u64.to_ne_bytes());
        v1_map[8..16].copy_from_slice(&2u64.to_ne_bytes());
        let v1_slot = 9usize;
        // SAFETY: the computed V1 slot offset lies inside the freshly mapped region.
        unsafe {
            std::ptr::write(
                v1_map
                    .as_mut_ptr()
                    .add(V1_HEADER_SIZE + v1_slot * V1_EVENT_SIZE)
                    .cast(),
                v1_orig,
            );
        }
        let v1_mmap = v1_map.make_read_only().unwrap();
        let v1_data = v1_mmap.as_ptr();
        let mut v1_reader = ShmEventReader {
            _backing: ShmBacking::Mmap(v1_mmap),
            data: v1_data,
            local_read_idx: 9,
            integrity_lost: false,
        };
        let v1_read = v1_reader.try_read().unwrap();
        assert_eq!(v1_read.sequence, v1_orig.sequence);
        assert_eq!(v1_read.exchange_id, v1_orig.exchange_id);
        assert_eq!(v1_read.event_type, v1_orig.event_type);
        assert_eq!(v1_read.symbol_id, v1_orig.symbol_id);
        assert_eq!(v1_read.order_id, v1_orig.order_id);
        assert_eq!(v1_read.fill_price, v1_orig.fill_price);
        assert_eq!(v1_read.fill_size, v1_orig.fill_size);
        assert_eq!(v1_read.remaining_size, v1_orig.remaining_size);
        assert_eq!(v1_read.fee_paid, v1_orig.fee_paid);
        assert_eq!(v1_read.is_ask, v1_orig.is_ask);

        let v2_orig = ShmPrivateEventV2::order_filled_with(OrderFilledV2Params {
            sequence: 4,
            exchange_id: 2,
            symbol_id: 1,
            exchange_order_id: 88,
            client_order_id: 99,
            order_index: 555,
            fill_price: 2500.5,
            fill_size: 0.75,
            remaining_size: 0.25,
            fee_paid: -0.012,
            is_ask: false,
            timestamp_ns: 1_700_000_000_123,
            trade_id: 9876,
        })
        .with_fee_source(FeeSource::RateDerived);
        let mut v2_reader = ring_v2(5, 2, v2_orig);
        v2_reader.local_read_idx = 4;
        let v2_read = v2_reader.try_read().unwrap();
        assert_eq!(v2_read.sequence, v2_orig.sequence);
        assert_eq!(v2_read.exchange_id, v2_orig.exchange_id);
        assert_eq!(v2_read.event_type, v2_orig.event_type);
        assert_eq!(v2_read.symbol_id, v2_orig.symbol_id);
        assert_eq!(v2_read.exchange_order_id, v2_orig.exchange_order_id);
        assert_eq!(v2_read.fill_price, v2_orig.fill_price);
        assert_eq!(v2_read.fill_size, v2_orig.fill_size);
        assert_eq!(v2_read.remaining_size, v2_orig.remaining_size);
        assert_eq!(v2_read.fee_paid, v2_orig.fee_paid);
        assert_eq!(v2_read.is_ask, v2_orig.is_ask);
        assert_eq!(v2_read.client_order_id, v2_orig.client_order_id);
        assert_eq!(v2_read.order_index, v2_orig.order_index);
        assert_eq!(v2_read.original_size, v2_orig.original_size);
        assert_eq!(v2_read.order_price, v2_orig.order_price);
        assert_eq!(v2_read.timestamp_ns, v2_orig.timestamp_ns);
        assert_eq!(v2_read.trade_id, v2_orig.trade_id);
        assert_eq!(v2_read.fee_source, v2_orig.fee_source);
    }

    #[test]
    fn miri_aligned_slice_v1_and_v2_event_rings() {
        let mut v1_buf = vec![Align64::default(); V1_TOTAL_SIZE / 64].into_boxed_slice();
        v1_buf[0].0[0..8].copy_from_slice(&1u64.to_ne_bytes());
        v1_buf[0].0[8..16].copy_from_slice(&2u64.to_ne_bytes());
        let ev1 = ShmPrivateEvent::order_created(0, 2, 1, 55, 0.25, true);
        // SAFETY: `v1_buf[1]` is 64B-aligned and zero-initialized; `ptr::write` avoids reading struct padding.
        unsafe {
            std::ptr::write(v1_buf[1..2].as_mut_ptr().cast::<ShmPrivateEvent>(), ev1);
        }
        // SAFETY: `v1_buf` is owned by this test and outlives the reader.
        let mut r1 = unsafe { ShmEventReader::from_aligned_slice(&mut v1_buf).unwrap() };
        assert_eq!(r1.try_read().unwrap().order_id, 55);
        assert!(r1.try_read().is_none());

        let mut v2_buf = vec![Align64::default(); V2_TOTAL_SIZE / 64].into_boxed_slice();
        v2_buf[0].0[0..8].copy_from_slice(&1u64.to_ne_bytes());
        v2_buf[0].0[8..16].copy_from_slice(&2u64.to_ne_bytes());
        v2_buf[0].0[16..24].copy_from_slice(&1u64.to_ne_bytes());
        let ev2 = ShmPrivateEventV2::order_created_with(OrderCreatedV2Params {
            sequence: 0,
            exchange_id: 2,
            symbol_id: 1,
            exchange_order_id: 88,
            client_order_id: 777,
            order_index: 9,
            price: 100.0,
            size: 0.5,
            is_ask: false,
            timestamp_ns: 1234,
        });
        // SAFETY: `v2_buf[1..3]` is 128B (2 x Align64, 64B-aligned) and `ptr::write` avoids struct padding reads.
        unsafe {
            std::ptr::write(v2_buf[1..3].as_mut_ptr().cast::<ShmPrivateEventV2>(), ev2);
        }
        let mut r2 = ShmEventReaderV2::from_boxed_aligned(v2_buf).unwrap();
        let got = r2.try_read().unwrap();
        assert_eq!(
            (got.sequence, got.client_order_id, got.timestamp_ns),
            (0, 777, 1234)
        );
        assert!(!r2.take_integrity_loss());
        let short = vec![Align64::default(); 2].into_boxed_slice();
        assert!(ShmEventReaderV2::from_boxed_aligned(short).is_err());
    }
}

#[cfg(loom)]
mod loom_tests {
    use super::*;

    struct AtomicV2SingleSlotRing {
        write_idx: sync_atomic::AtomicU64,
        generation: sync_atomic::AtomicU64,
        producer_epoch: sync_atomic::AtomicU64,
        seq_word: sync_atomic::AtomicU64,
        cloid_word: sync_atomic::AtomicU64,
        price_word: sync_atomic::AtomicU64,
        ts_word: sync_atomic::AtomicU64,
    }

    impl AtomicV2SingleSlotRing {
        fn new() -> Self {
            Self {
                write_idx: sync_atomic::AtomicU64::new(0),
                generation: sync_atomic::AtomicU64::new(0),
                producer_epoch: sync_atomic::AtomicU64::new(0),
                seq_word: sync_atomic::AtomicU64::new(0),
                cloid_word: sync_atomic::AtomicU64::new(0),
                price_word: sync_atomic::AtomicU64::new(0),
                ts_word: sync_atomic::AtomicU64::new(0),
            }
        }

        fn write_flip(&self, seq: u64, gen_base: u64) {
            self.generation
                .store(gen_base + 1, sync_atomic::Ordering::Release);
            sync_atomic::fence(sync_atomic::Ordering::Release);
            self.seq_word.store(seq, sync_atomic::Ordering::Relaxed);
            self.cloid_word
                .store(200 + seq, sync_atomic::Ordering::Relaxed);
            self.price_word.store(
                (1000.0 + seq as f64).to_bits(),
                sync_atomic::Ordering::Relaxed,
            );
            self.ts_word
                .store((seq + 1) * 1000, sync_atomic::Ordering::Relaxed);
            self.write_idx
                .store(seq + 1, sync_atomic::Ordering::Release);
            self.generation
                .store(gen_base + 2, sync_atomic::Ordering::Release);
        }
    }

    impl V2RingAccess for AtomicV2SingleSlotRing {
        fn load_write_idx(&self) -> u64 {
            let val = self.write_idx.load(sync_atomic::Ordering::Acquire);
            sync_atomic::fence(sync_atomic::Ordering::Acquire);
            val
        }
        fn load_generation(&self) -> u64 {
            self.generation.load(sync_atomic::Ordering::Acquire)
        }
        fn load_producer_epoch(&self) -> u64 {
            self.producer_epoch.load(sync_atomic::Ordering::Acquire)
        }
        fn load_slot_words(&self, _slot: usize) -> [u64; 16] {
            let mut w = [0u64; 16];
            w[0] = self.seq_word.load(sync_atomic::Ordering::Relaxed);
            w[8] = self.cloid_word.load(sync_atomic::Ordering::Relaxed);
            w[11] = self.price_word.load(sync_atomic::Ordering::Relaxed);
            w[12] = self.ts_word.load(sync_atomic::Ordering::Relaxed);
            w
        }
    }

    #[test]
    fn loom_single_slot_v2_event_ring() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(2);
        builder.check(|| {
            let ring = loom::sync::Arc::new(AtomicV2SingleSlotRing::new());
            let w = loom::sync::Arc::clone(&ring);
            let writer = loom::thread::spawn(move || {
                w.write_flip(0, 0);
                w.write_flip(1, 2);
            });
            let validate = |ev: &ShmPrivateEventV2| {
                let s = ev.sequence;
                assert!(s == 0 || s == 1, "unexpected seq {s}");
                assert_eq!(ev.client_order_id, 200 + s as i64);
                assert_eq!(ev.order_price, 1000.0 + s as f64);
                assert_eq!(ev.timestamp_ns, (s + 1) * 1000);
            };
            let (mut ridx, mut ep, mut lost) = (0, 0, false);
            if let Some(ev) = try_read_v2_ring(&*ring, 1, 2, &mut ridx, &mut ep, &mut lost) {
                validate(&ev);
            }
            writer.join().unwrap();
            while let Some(ev) = try_read_v2_ring(&*ring, 1, 2, &mut ridx, &mut ep, &mut lost) {
                validate(&ev);
            }
            assert_eq!(ridx, 2);
        });
    }
}
