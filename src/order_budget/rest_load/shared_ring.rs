//! Lock-free crash-safe cross-process shared IP REST weight ring (`ALPHRST1`, 49,216 B).
//!
//! Layout (`#[repr(C)]`, 49,216 bytes = 12 × 4096B pages):
//! - Header (64 bytes):
//!   - `magic: [u8; 8]` (`b"ALPHRST1"`)
//!   - `cursors: [AtomicU64; 3]` (`HL=0`, `Arcus=1`, `Bulk=2`)
//!   - `cooldown_until_ms: [AtomicU64; 3]`
//!   - `reserved: AtomicU64`
//! - Rings (`3 × 2048 × AtomicU64` = 49,152 bytes):
//!   - Each slot packs `bits 63..20 = unix_ms` (44 bits, ~557 years) and `bits 19..0 = weight`.
//!   - Single `Release` atomic store per write: zero `flock`, zero SIGKILL tearing.

use memmap2::MmapMut;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) const RING_SLOTS: usize = 2048;
pub(crate) const VENUE_COUNT: usize = 3;
pub(crate) const RING_MAGIC: [u8; 8] = *b"ALPHRST1";
pub(crate) const WEIGHT_MASK: u64 = (1_u64 << 20) - 1;
const WINDOW_MS: u64 = 60_001;
const DEFAULT_RING_PATH: &str = "/var/lib/aleph-tx/locks/rest_load_ip_v1.ring";
const ENV_RING_PATH: &str = "ALEPH_SHARED_REST_LOAD_PATH";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum RestVenueIdx {
    Hl = 0,
    Arcus = 1,
    Bulk = 2,
}

#[repr(C)]
struct SharedRestLoadLayout {
    magic: [u8; 8],
    cursors: [AtomicU64; VENUE_COUNT],
    cooldown_until_ms: [AtomicU64; VENUE_COUNT],
    reserved: AtomicU64,
    rings: [[AtomicU64; RING_SLOTS]; VENUE_COUNT],
}

const _: () = {
    assert!(std::mem::size_of::<SharedRestLoadLayout>() == 49_216);
    assert!(std::mem::align_of::<SharedRestLoadLayout>() == 8);
};

#[inline]
fn pack_entry(unix_ms: u64, weight: u32) -> u64 {
    (unix_ms << 20) | (u64::from(weight) & WEIGHT_MASK)
}

#[inline]
fn unpack_entry(raw: u64) -> (u64, u32) {
    (raw >> 20, (raw & WEIGHT_MASK) as u32)
}

/// Memory-mapped cross-process REST load ring shared across co-located runners on one IP.
pub(crate) struct SharedRestLoadRing {
    mmap: MmapMut,
}

// SAFETY: Every mutable access inside `SharedRestLoadLayout` goes through `AtomicU64`
// after header magic initialization; the underlying mmap stays pinned for `self`'s lifetime.
unsafe impl Send for SharedRestLoadRing {}
// SAFETY: All interior reads/writes use atomic operations on `AtomicU64` cells inside the mmap.
unsafe impl Sync for SharedRestLoadRing {}

impl SharedRestLoadRing {
    pub(crate) fn open_configured() -> Option<Self> {
        let path = match std::env::var_os(ENV_RING_PATH) {
            Some(v) if !v.is_empty() => PathBuf::from(v),
            _ => PathBuf::from(DEFAULT_RING_PATH),
        };
        Self::open(&path)
    }

    pub(crate) fn open(path: &Path) -> Option<Self> {
        let parent = path.parent()?;
        if !parent.is_dir() {
            return None;
        }
        #[cfg(unix)]
        let file = {
            use std::os::unix::fs::OpenOptionsExt;
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(path)
                .ok()?
        };
        #[cfg(not(unix))]
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .ok()?;

        let expected = std::mem::size_of::<SharedRestLoadLayout>() as u64;
        if file.metadata().ok()?.len() < expected {
            file.set_len(expected).ok()?;
        }
        // SAFETY: `file` is sized to at least `sizeof(SharedRestLoadLayout)` and we only access
        // aligned `AtomicU64` slots after verifying/stamping `RING_MAGIC`.
        let mut mmap = unsafe { MmapMut::map_mut(&file).ok()? };
        if mmap.len() < expected as usize
            || !(mmap.as_ptr() as usize)
                .is_multiple_of(std::mem::align_of::<SharedRestLoadLayout>())
        {
            return None;
        }
        if mmap[..8] != RING_MAGIC {
            mmap.fill(0);
            mmap[..8].copy_from_slice(&RING_MAGIC);
            let _ = mmap.flush();
        }
        Some(Self { mmap })
    }

    #[inline]
    fn layout(&self) -> &SharedRestLoadLayout {
        // SAFETY: `open` verified length, 8-byte alignment, and `RING_MAGIC`.
        unsafe { &*(self.mmap.as_ptr().cast::<SharedRestLoadLayout>()) }
    }

    pub(crate) fn record(&self, venue: RestVenueIdx, unix_ms: u64, weight: u32) {
        if weight == 0 || unix_ms == 0 {
            return;
        }
        let layout = self.layout();
        let idx = venue as usize;
        let slot = (layout.cursors[idx].fetch_add(1, Ordering::AcqRel) as usize) % RING_SLOTS;
        layout.rings[idx][slot].store(pack_entry(unix_ms, weight), Ordering::Release);
    }

    pub(crate) fn sum_recent(&self, venue: RestVenueIdx, now_unix_ms: u64) -> u32 {
        let layout = self.layout();
        let idx = venue as usize;
        let mut total = 0_u32;
        for cell in &layout.rings[idx] {
            let raw = cell.load(Ordering::Acquire);
            if raw == 0 {
                continue;
            }
            let (ts, w) = unpack_entry(raw);
            if ts > 0 && now_unix_ms >= ts && now_unix_ms.saturating_sub(ts) < WINDOW_MS {
                total = total.saturating_add(w);
            }
        }
        total
    }

    pub(crate) fn wait_ms_for_budget(
        &self,
        venue: RestVenueIdx,
        now_unix_ms: u64,
        needed: u32,
        max_60s: u32,
    ) -> u64 {
        if needed == 0 {
            return 0;
        }
        let layout = self.layout();
        let idx = venue as usize;
        let mut active: Vec<(u64, u32)> = Vec::new();
        let mut total = 0_u32;
        for cell in &layout.rings[idx] {
            let raw = cell.load(Ordering::Acquire);
            if raw == 0 {
                continue;
            }
            let (ts, w) = unpack_entry(raw);
            if ts > 0 && now_unix_ms >= ts && now_unix_ms.saturating_sub(ts) < WINDOW_MS {
                total = total.saturating_add(w);
                active.push((ts, w));
            }
        }
        if total.saturating_add(needed) <= max_60s {
            return 0;
        }
        active.sort_unstable_by_key(|&(ts, _)| ts);
        let target_remaining = max_60s.saturating_sub(needed);
        let mut freed = 0_u32;
        for &(ts, w) in &active {
            freed = freed.saturating_add(w);
            if total.saturating_sub(freed) <= target_remaining {
                return ts.saturating_add(WINDOW_MS).saturating_sub(now_unix_ms);
            }
        }
        active.last().map_or(0, |&(ts, _)| {
            ts.saturating_add(WINDOW_MS).saturating_sub(now_unix_ms)
        })
    }

    pub(crate) fn record_cooldown(&self, venue: RestVenueIdx, until_unix_ms: u64) {
        let cell = &self.layout().cooldown_until_ms[venue as usize];
        let _ = cell.fetch_max(until_unix_ms, Ordering::AcqRel);
    }

    pub(crate) fn cooldown_until_ms(&self, venue: RestVenueIdx) -> u64 {
        self.layout().cooldown_until_ms[venue as usize].load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_rest_load_ring_shares_weights_wraparound_and_cooldown_across_handles() {
        let path =
            std::env::temp_dir().join(format!("aleph_shared_rest_ring_{}.bin", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let writer = SharedRestLoadRing::open(&path).expect("open writer");
        let reader = SharedRestLoadRing::open(&path).expect("open reader");

        let t0 = 1_800_000_000_000_u64;
        writer.record(RestVenueIdx::Hl, t0, 200);
        reader.record(RestVenueIdx::Hl, t0 + 1_000, 150);
        writer.record(RestVenueIdx::Arcus, t0 + 500, 44);
        writer.record(RestVenueIdx::Bulk, t0 + 500, 12);

        assert_eq!(reader.sum_recent(RestVenueIdx::Hl, t0 + 2_000), 350);
        assert_eq!(writer.sum_recent(RestVenueIdx::Arcus, t0 + 2_000), 44);
        assert_eq!(reader.sum_recent(RestVenueIdx::Bulk, t0 + 2_000), 12);
        // After 60_001ms oldest HL entry (200) expires while 150 stays active.
        assert_eq!(reader.sum_recent(RestVenueIdx::Hl, t0 + 60_001), 150);

        // Cooldown high-water mark is shared atomically across handles.
        writer.record_cooldown(RestVenueIdx::Arcus, t0 + 30_000);
        assert_eq!(reader.cooldown_until_ms(RestVenueIdx::Arcus), t0 + 30_000);

        // Wrap-around beyond 2048 slots never panics and retains the latest 2048 writes.
        let t_wrap = t0 + 200_000;
        for i in 0..(RING_SLOTS + 32) {
            writer.record(RestVenueIdx::Bulk, t_wrap + (i as u64), 1);
        }
        assert_eq!(
            reader.sum_recent(RestVenueIdx::Bulk, t_wrap + (RING_SLOTS as u64) + 50),
            RING_SLOTS as u32
        );
        let _ = std::fs::remove_file(&path);
    }
}
