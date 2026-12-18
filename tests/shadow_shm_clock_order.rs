use aleph_domain::{Clock, MonotonicNs};
use aleph_tx::runtime::runners::shadow::{ShadowOutput, TrackKind, run_shm_with_clock};
use aleph_tx::shm_reader::{NUM_EXCHANGES, NUM_SYMBOLS, SHM_MAGIC_V12};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

const START: u64 = 1_797_548_355_000;
#[derive(Clone)]
struct FixtureClock {
    wall_calls: Arc<AtomicU64>,
    mono_calls: Arc<AtomicU64>,
    file: Arc<File>,
    symbol: u16,
    venues: Vec<u8>,
    sample_before_publish: bool,
}

fn publish(file: &File, symbol: u16, venues: &[u8], millis: u64, version: u64) {
    for &venue in venues {
        let offset = NUM_SYMBOLS * 8 + (symbol as usize * NUM_EXCHANGES + venue as usize) * 64;
        let mut slot = [0u8; 64];
        slot[0..4].copy_from_slice(&(2 * version as u32).to_le_bytes());
        slot[4] = 1;
        slot[5] = venue;
        slot[6..8].copy_from_slice(&symbol.to_le_bytes());
        for (i, x) in [
            (millis * 1_000_000),
            100.0f64.to_bits(),
            5.0f64.to_bits(),
            100.2f64.to_bits(),
            4.0f64.to_bits(),
            millis * 1_000_000,
        ]
        .into_iter()
        .enumerate()
        {
            slot[8 + i * 8..16 + i * 8].copy_from_slice(&x.to_le_bytes());
        }
        file.write_all_at(&slot, offset as u64).unwrap();
    }
    file.write_all_at(&version.to_le_bytes(), (symbol as usize * 8) as u64)
        .unwrap();
}
impl Clock for FixtureClock {
    fn now_monotonic_ns(&self) -> MonotonicNs {
        let call = self.mono_calls.fetch_add(1, Ordering::SeqCst);
        MonotonicNs(if call < 2 { call + 1 } else { 2_000_000_001 })
    }
    fn now_unix_ns(&self) -> u64 {
        let call = self.wall_calls.fetch_add(1, Ordering::SeqCst);
        if call == 1 {
            // A writer publishes after sampling the decision wall clock.
            // This occurs synchronously in the fixture, with no concurrent
            // payload reads, and advances the actual per-symbol version.
            publish(&self.file, self.symbol, &self.venues, START + 1, 2);
            if self.sample_before_publish {
                START * 1_000_000
            } else {
                (START + 1) * 1_000_000
            }
        } else if call == 0 {
            START * 1_000_000
        } else {
            (START + 1) * 1_000_000
        }
    }
}
fn case(
    root: &Path,
    track: TrackKind,
    config: &Path,
    symbol: u16,
    venues: Vec<u8>,
    sample_before_publish: bool,
) -> u64 {
    let name = format!("{:?}-{}.shm", track, sample_before_publish);
    let path = root.join(name);
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    f.set_len((NUM_SYMBOLS * 8 + NUM_SYMBOLS * NUM_EXCHANGES * 64) as u64)
        .unwrap();
    f.write_all_at(&SHM_MAGIC_V12, (NUM_SYMBOLS * 8 + 48) as u64)
        .unwrap();
    publish(&f, symbol, &venues, START, 1);
    let clock = FixtureClock {
        wall_calls: Arc::new(AtomicU64::new(0)),
        mono_calls: Arc::new(AtomicU64::new(0)),
        file: Arc::new(f),
        symbol,
        venues,
        sample_before_publish,
    };
    let result = run_shm_with_clock(
        track,
        config,
        path.to_str().unwrap(),
        1,
        NUM_SYMBOLS,
        &clock,
    )
    .unwrap();
    let count = match result {
        ShadowOutput::Track02(report) => report.clock_regression_drops,
        ShadowOutput::Track03(report) => report.clock_regression_drops,
        _ => panic!("wrong kind"),
    };
    println!(
        "{:?} sample_before_publish={} clock_regression_drops={} wall_calls={}",
        track,
        sample_before_publish,
        count,
        clock.wall_calls.load(Ordering::SeqCst)
    );
    drop(clock);
    std::fs::remove_file(path).unwrap();
    count
}
#[test]
fn shadow_takes_decision_clock_after_targeted_book_snapshot() {
    let temp = std::env::temp_dir().join(format!("aleph-shadow-clock-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&temp).unwrap();
    struct Guard(std::path::PathBuf);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let guard = Guard(temp);
    let d = guard.0.as_path();
    for (track, config, symbol, venues) in [
        (
            TrackKind::Track02,
            Path::new("examples/track02_shielded_maker_hedge_shadow.toml"),
            1002,
            vec![6, 7, 8],
        ),
        (
            TrackKind::Track03,
            Path::new("examples/track03_queue_priority_mm_shadow.toml"),
            1006,
            vec![2, 7],
        ),
    ] {
        let positive = case(d, track, config, symbol, venues.clone(), true);
        let control = case(d, track, config, symbol, venues, false);
        assert_eq!(positive, 0);
        assert_eq!(control, 0);
    }
}
