//! Real mmap-backed SHM read-latency microbenchmark and CI smoke harness.
//!
//! Full release benchmark:
//! `cargo test --offline --locked --release -p aleph-shm --lib benchmark_shm_read_latency_histograms -- --ignored --nocapture`

use crate::{
    DEPTH_LEVELS, DEPTH_MAGIC_V12, FEEDER_RECEIPT_NS_OFFSET, NUM_EXCHANGES, NUM_SYMBOLS,
    PriceLevel, SHM_MAGIC_V12, ShmBboMessage, ShmDepthReader, ShmDepthSnapshot, ShmEventReaderV2,
    ShmPrivateEventV2, ShmReader,
};
use aleph_abi::OrderCreatedV2Params;
use std::fs::{self, OpenOptions};
use std::hint::black_box;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering, fence};
use std::time::Instant;

const BBO_VER_BYTES: usize = 8;
const BBO_SLOT_BYTES: usize = 64;
const DEPTH_HDR_BYTES: usize = 16_384;
const DEPTH_SLOT_BYTES: usize = 256;
const V2_SLOTS: usize = 1024;
const V2_HDR_BYTES: usize = 64;
const V2_EVENT_BYTES: usize = 128;
const V2_TOTAL_BYTES: usize = V2_HDR_BYTES + V2_SLOTS * V2_EVENT_BYTES;

struct TempShmFile(PathBuf);
impl TempShmFile {
    fn create(prefix: &str, bytes: &[u8]) -> Self {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        fs::write(&path, bytes).expect("write temp SHM file");
        Self(path)
    }
    fn path_str(&self) -> &str {
        self.0.to_str().expect("valid UTF-8 temp path")
    }
}
impl Drop for TempShmFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[derive(Debug, Clone, Copy)]
struct LatencyStats {
    op: &'static str,
    reads: usize,
    mean_ns: f64,
    p50_ns: f64,
    p95_ns: f64,
    p99_ns: f64,
    p99_9_ns: f64,
}

fn summarize(op: &'static str, batch: usize, mut s: Vec<f64>) -> LatencyStats {
    assert!(!s.is_empty());
    s.sort_by(f64::total_cmp);
    let n = s.len();
    let pct = |p: f64| s[((p / 100.0) * (n - 1) as f64).round() as usize];
    LatencyStats {
        op,
        reads: n * batch,
        mean_ns: s.iter().sum::<f64>() / n as f64,
        p50_ns: pct(50.0),
        p95_ns: pct(95.0),
        p99_ns: pct(99.0),
        p99_9_ns: pct(99.9),
    }
}

fn measure_batches<F: FnMut()>(
    op: &'static str,
    total: usize,
    batch: usize,
    mut f: F,
) -> LatencyStats {
    let batches = (total / batch).max(1);
    let mut samples = Vec::with_capacity(batches);
    for _ in 0..batches {
        let start = Instant::now();
        for _ in 0..batch {
            f();
        }
        samples.push(start.elapsed().as_nanos() as f64 / batch as f64);
    }
    summarize(op, batch, samples)
}

fn bench_bbo_read_slot(total_reads: usize, batch: usize) -> LatencyStats {
    let mut buf = vec![0u8; NUM_SYMBOLS * BBO_VER_BYTES + 2 * NUM_EXCHANGES * BBO_SLOT_BYTES];
    let magic_off = NUM_SYMBOLS * BBO_VER_BYTES + FEEDER_RECEIPT_NS_OFFSET;
    buf[magic_off..magic_off + 16].copy_from_slice(&SHM_MAGIC_V12);
    let (sym, exch) = (1u16, 2u8);
    let off = NUM_SYMBOLS * BBO_VER_BYTES
        + (sym as usize * NUM_EXCHANGES + exch as usize) * BBO_SLOT_BYTES;
    let msg = ShmBboMessage {
        seqlock: 4,
        msg_type: 1,
        exchange_id: exch,
        symbol_id: sym,
        timestamp_ns: 1_800_000_000_000_000_000,
        bid_price: 100.25,
        bid_size: 12.5,
        ask_price: 100.30,
        ask_size: 8.75,
        ..Default::default()
    };
    // SAFETY: `off` lies within `buf` with room for 64-byte `ShmBboMessage`.
    unsafe { std::ptr::write_unaligned(buf.as_mut_ptr().add(off).cast(), msg) };
    let file = TempShmFile::create("aleph-bench-bbo", &buf);
    let mut reader = ShmReader::open(file.path_str(), 2).expect("open BBO SHM");
    for _ in 0..256 {
        let got = black_box(reader.read_slot(sym, exch)).expect("valid BBO slot");
        assert_eq!(got.timestamp_ns, msg.timestamp_ns);
    }
    let stats = measure_batches("ShmReader::read_slot", total_reads, batch, || {
        black_box(reader.read_slot(black_box(sym), black_box(exch)));
    });
    assert_eq!(reader.exhausted_spins(), 0);
    stats
}

fn bench_depth_read_slot(total_reads: usize, batch: usize) -> LatencyStats {
    let mut buf = vec![0u8; DEPTH_HDR_BYTES + 2 * NUM_EXCHANGES * DEPTH_SLOT_BYTES];
    let magic_off = DEPTH_HDR_BYTES + std::mem::offset_of!(ShmDepthSnapshot, _reserved);
    buf[magic_off..magic_off + 16].copy_from_slice(&DEPTH_MAGIC_V12);
    let (sym, exch) = (1u16, 2u8);
    let off = DEPTH_HDR_BYTES + (sym as usize * NUM_EXCHANGES + exch as usize) * DEPTH_SLOT_BYTES;
    let snap = ShmDepthSnapshot {
        seqlock: 4,
        exchange_id: exch,
        symbol_id: sym,
        timestamp_ns: 1_800_000_000_000_000_000,
        bids: [PriceLevel {
            price: 100.25,
            size: 12.5,
        }; DEPTH_LEVELS],
        asks: [PriceLevel {
            price: 100.30,
            size: 8.75,
        }; DEPTH_LEVELS],
        ..Default::default()
    };
    // SAFETY: `off` lies within `buf` with room for 256-byte `ShmDepthSnapshot`.
    unsafe { std::ptr::write_unaligned(buf.as_mut_ptr().add(off).cast(), snap) };
    let file = TempShmFile::create("aleph-bench-depth", &buf);
    let reader = ShmDepthReader::open(file.path_str(), 2).expect("open depth SHM");
    for _ in 0..256 {
        let got = black_box(reader.read_slot(sym, exch)).expect("valid depth slot");
        assert_eq!(got.timestamp_ns, snap.timestamp_ns);
    }
    let stats = measure_batches("ShmDepthReader::read_slot", total_reads, batch, || {
        black_box(reader.read_slot(black_box(sym), black_box(exch)));
    });
    assert_eq!(reader.exhausted_spins(), 0);
    stats
}

fn bench_event_v2_try_pop(total_reads: usize, batch: usize) -> LatencyStats {
    assert!(batch <= V2_SLOTS / 2);
    let mut init = vec![0u8; V2_TOTAL_BYTES];
    init[8..16].copy_from_slice(&2u64.to_ne_bytes());
    init[16..24].copy_from_slice(&1u64.to_ne_bytes());
    let file = TempShmFile::create("aleph-bench-ev2", &init);
    let rw = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&file.0)
        .expect("open V2 rw");
    // SAFETY: `rw` is opened read/write with length `V2_TOTAL_BYTES` and outlives `writer_map`.
    let mut writer_map = unsafe { memmap2::MmapMut::map_mut(&rw) }.expect("mmap V2 rw");
    let mut reader = ShmEventReaderV2::new(&file.0).expect("open V2 reader");
    let (mut next_seq, batches) = (0u64, (total_reads / batch).max(1));
    let mut samples = Vec::with_capacity(batches);
    let mut ev = ShmPrivateEventV2::order_created_with(OrderCreatedV2Params {
        sequence: 0,
        exchange_id: 2,
        symbol_id: 1,
        exchange_order_id: 1000,
        client_order_id: 2000,
        order_index: 0,
        price: 100.25,
        size: 1.0,
        is_ask: false,
        timestamp_ns: 1_800_000_000_000_000_000,
    });
    for _ in 0..batches {
        for _ in 0..batch {
            ev.sequence = next_seq;
            ev.exchange_order_id = 1000 + next_seq;
            ev.timestamp_ns = 1_800_000_000_000_000_000 + next_seq;
            let off = V2_HDR_BYTES + ((next_seq as usize) % V2_SLOTS) * V2_EVENT_BYTES;
            // SAFETY: `off + size_of::<ShmPrivateEventV2>() <= V2_TOTAL_BYTES` inside `writer_map`
            // (64-byte-aligned); `write_unaligned` is sound regardless of struct alignment.
            unsafe { std::ptr::write_unaligned(writer_map.as_mut_ptr().add(off).cast(), ev) };
            next_seq += 1;
        }
        fence(Ordering::Release);
        // SAFETY: offset 0 is the 8-byte-aligned `write_idx` atomic header field.
        unsafe {
            (*writer_map.as_mut_ptr().cast::<AtomicU64>()).store(next_seq, Ordering::Release)
        };
        let start = Instant::now();
        for _ in 0..batch {
            black_box(reader.try_pop());
        }
        samples.push(start.elapsed().as_nanos() as f64 / batch as f64);
    }
    assert!(!reader.take_integrity_loss());
    assert_eq!(reader.local_read_idx(), (batches * batch) as u64);
    summarize("ShmEventReaderV2::try_pop", batch, samples)
}

#[test]
fn shm_latency_histogram_smoke() {
    for s in [
        bench_bbo_read_slot(1_000, 10),
        bench_depth_read_slot(1_000, 10),
        bench_event_v2_try_pop(1_000, 10),
    ] {
        assert_eq!(s.reads, 1_000);
        assert!(s.p50_ns.is_finite() && s.p50_ns >= 0.0 && s.p99_9_ns >= s.p50_ns);
    }
}

#[test]
#[ignore]
fn benchmark_shm_read_latency_histograms() {
    println!("\n=== AlephTX SHM Read-Latency (100,000 real mmap reads, batch=32) ===");
    println!(
        "{:<28} {:>8} {:>9} {:>9} {:>9} {:>9} {:>9}",
        "op", "reads", "mean_ns", "p50_ns", "p95_ns", "p99_ns", "p99.9_ns"
    );
    for s in [
        bench_bbo_read_slot(100_000, 32),
        bench_depth_read_slot(100_000, 32),
        bench_event_v2_try_pop(100_000, 32),
    ] {
        let (op, r, m, p50, p95, p99, p999) = (
            s.op, s.reads, s.mean_ns, s.p50_ns, s.p95_ns, s.p99_ns, s.p99_9_ns,
        );
        println!("{op:<28} {r:>8} {m:>9.2} {p50:>9.2} {p95:>9.2} {p99:>9.2} {p999:>9.2}");
        println!(
            "{{\"schema\":\"aleph_shm_latency_v1\",\"op\":\"{op}\",\"reads\":{r},\"mean_ns\":{m:.3},\"p50_ns\":{p50:.3},\"p95_ns\":{p95:.3},\"p99_ns\":{p99:.3},\"p99_9_ns\":{p999:.3}}}"
        );
        assert_eq!(r, 100_000);
    }
}
