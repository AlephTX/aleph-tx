use super::*;
use crate::shm_reader::SHM_MAGIC_V12;
use std::fs;
use std::path::PathBuf;

struct TempFileGuard(PathBuf);
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn write_valid_bbo(
    buf: &mut [u8],
    version_hdr: usize,
    symbol_id: u16,
    exch: u8,
    ts_ms: u64,
    bid: f64,
    ask: f64,
) {
    let off = version_hdr + (usize::from(symbol_id) * NUM_EXCHANGES + usize::from(exch)) * 64;
    buf[off..off + 4].copy_from_slice(&2_u32.to_le_bytes());
    buf[off + 4] = 1;
    buf[off + 5] = exch;
    buf[off + 6..off + 8].copy_from_slice(&symbol_id.to_le_bytes());
    buf[off + 8..off + 16].copy_from_slice(&(ts_ms * 1_000_000).to_le_bytes());
    buf[off + 16..off + 24].copy_from_slice(&bid.to_le_bytes());
    buf[off + 24..off + 32].copy_from_slice(&5.0_f64.to_le_bytes());
    buf[off + 32..off + 40].copy_from_slice(&ask.to_le_bytes());
    buf[off + 40..off + 48].copy_from_slice(&4.0_f64.to_le_bytes());
    buf[off + 48..off + 56].copy_from_slice(&(ts_ms * 1_000_000).to_le_bytes());
}

fn write_stuck_odd_seqlock(buf: &mut [u8], version_hdr: usize, symbol_id: u16, exch: u8) {
    let off = version_hdr + (usize::from(symbol_id) * NUM_EXCHANGES + usize::from(exch)) * 64;
    buf[off..off + 4].copy_from_slice(&1_u32.to_le_bytes());
}

#[test]
fn targeted_slot_reads_ignore_unrelated_stuck_exchange_seqlocks() {
    let dir = std::env::temp_dir();
    let uid = uuid::Uuid::new_v4();
    let bbo_path = dir.join(format!("slot_iso_bbo_{uid}.shm"));
    let depth_path = dir.join(format!("slot_iso_depth_{uid}.shm"));
    let _bbo_guard = TempFileGuard(bbo_path.clone());

    let version_hdr = NUM_SYMBOLS * 8;
    let total = version_hdr + NUM_SYMBOLS * NUM_EXCHANGES * 64;
    let mut buf = vec![0_u8; total];
    buf[version_hdr + 48..version_hdr + 64].copy_from_slice(&SHM_MAGIC_V12);

    let sym: u16 = 1007;
    let now_ms: u64 = 1_797_548_355_000;
    write_valid_bbo(&mut buf, version_hdr, sym, 7, now_ms, 100.0, 100.2);
    write_valid_bbo(&mut buf, version_hdr, sym, 10, now_ms, 100.1, 100.3);
    // Unrelated exchange 8 (e.g. LighterRH in a zero-Lighter portfolio) stuck odd mid-write.
    write_stuck_odd_seqlock(&mut buf, version_hdr, sym, 8);
    fs::write(&bbo_path, &buf).unwrap();

    let cfg = ShmPairFeedConfig {
        enabled: true,
        bbo_shm_path: bbo_path.display().to_string(),
        depth_shm_path: depth_path.display().to_string(),
        symbol_id: usize::from(sym),
        primary_exchange_id: 7,
        hedge_exchange_id: 10,
    };
    let feed = GenericShmBookFeed::open(&cfg).unwrap().unwrap();

    let t0 = std::time::Instant::now();
    let (p, h) = feed
        .read_pair()
        .expect("pair read must ignore stuck unrelated exchange 8");
    let (pf, hf) = feed
        .read_pair_fast()
        .expect("fast pair read must ignore stuck unrelated exchange 8");
    let e7 = feed
        .read_exchange(7)
        .expect("single exchange read must ignore stuck unrelated exchange 8");
    let e10 = feed
        .read_exchange_fast(10)
        .expect("fast single exchange read must ignore stuck unrelated exchange 8");
    let elapsed = t0.elapsed();

    assert_eq!(p.source_ms, now_ms);
    assert_eq!(h.source_ms, now_ms);
    assert_eq!(pf.bid_px, 100.0);
    assert_eq!(hf.ask_px, 100.3);
    assert_eq!(e7.source_ms, now_ms);
    assert_eq!(e10.bid_px, 100.1);
    assert_eq!(feed.bbo.exhausted_spins(), 0);
    assert!(feed.read_exchange_fast(9).is_none());
    assert_eq!(feed.reads[9].failed.load(Ordering::Relaxed), 1);
    for idx in [7, 10] {
        let stats = &feed.reads[idx];
        assert_eq!(
            (
                stats.l2.load(Ordering::Relaxed),
                stats.detached.load(Ordering::Relaxed),
                stats.bbo_frames_seen.load(Ordering::Relaxed)
            ),
            (0, 3, 1)
        );
        assert_eq!((stats.l1(), stats.failed.load(Ordering::Relaxed)), (3, 0));
    }
    assert!(
        elapsed < std::time::Duration::from_millis(20),
        "targeted slot reads should never stall on unrelated stuck slots, took {elapsed:?}"
    );
}
