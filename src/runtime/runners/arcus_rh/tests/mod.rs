mod breakers_and_risk;
mod cli_check_replay;
mod emergency_flatten;
mod fake_api;
mod fake_server;
mod fill_identity;
mod fills_pagination;
mod lease_recovery;
mod live_lifecycle;
mod reconcile_identity;
mod reconcile_orders;
mod rh_hedge_and_lease;
mod virtual_clock_fault_replay;
mod wire_journal_parity;
mod ws_reconnect;
mod ws_recovery;
mod zero_fill_ioc;

use super::live_ops::CanaryLoopOptions;
use crate::order_budget::IpReadBucketGuard;
use crate::shm_reader::{NUM_EXCHANGES, NUM_SYMBOLS, SHM_MAGIC_V12, ShmBboMessage};
use crate::strategy::arcus_rh_turnover::{
    ArcusMakerOms, ArcusRhTurnoverConfig, MakerPlaceSubmit, OrderSide, VenueBook,
};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

pub(super) fn temp_file(name: &str, body: &str) -> PathBuf {
    let id = uuid::Uuid::new_v4();
    let path = env::temp_dir().join(format!("arht_{id}_{name}"));
    fs::write(&path, body).unwrap();
    path
}

pub(super) fn write_test_shm_file(
    path: &Path,
    symbol_id: u16,
    arc_exch: u8,
    rh_exch: u8,
    arc_book: Option<(f64, f64, f64, f64, u64)>,
    rh_book: Option<(f64, f64, f64, f64, u64)>,
) {
    let header_bytes = NUM_SYMBOLS * 8;
    let slot_size = std::mem::size_of::<ShmBboMessage>();
    let total = header_bytes + NUM_SYMBOLS * NUM_EXCHANGES * slot_size;
    let mut buf = vec![0_u8; total];
    let magic_offset = header_bytes + 48;
    buf[magic_offset..magic_offset + 16].copy_from_slice(&SHM_MAGIC_V12);

    let write_slot = |buf: &mut [u8], exch: u8, data: (f64, f64, f64, f64, u64)| {
        let offset =
            header_bytes + (usize::from(symbol_id) * NUM_EXCHANGES + usize::from(exch)) * slot_size;
        let msg = ShmBboMessage {
            seqlock: 2,
            msg_type: 1,
            exchange_id: exch,
            symbol_id,
            timestamp_ns: data.4,
            bid_price: data.0,
            bid_size: data.2,
            ask_price: data.1,
            ask_size: data.3,
            _reserved: [0; 16],
        };
        // SAFETY: `msg` is a fully initialized `#[repr(C)]` value and `slot_size` is its size.
        let raw = unsafe {
            std::slice::from_raw_parts((&msg as *const ShmBboMessage).cast::<u8>(), slot_size)
        };
        buf[offset..offset + slot_size].copy_from_slice(raw);
    };
    if let Some(d) = arc_book {
        write_slot(&mut buf, arc_exch, d);
    }
    if let Some(d) = rh_book {
        write_slot(&mut buf, rh_exch, d);
    }
    fs::write(path, buf).unwrap();
}

pub(super) fn base_live_test_cfg(dir: &Path, shm_path: &Path) -> ArcusRhTurnoverConfig {
    let cfg = ArcusRhTurnoverConfig {
        dry_run: false,
        live_enabled: true,
        require_arcus_cancel_lease: true,
        shm_enabled: true,
        bbo_shm_path: shm_path.display().to_string(),
        journal_path: dir.join("journal.ndjson"),
        daily_loss_state_path: dir.join("daily_loss.json"),
        entry_edge_bps: -1.0,
        fx_drag_bps: 0.0,
        poll_interval_ms: 10,
        max_book_age_ms: 5_000,
        cancel_lease_lifetime_secs: 30,
        cancel_lease_refresh_after_secs: 10,
        cancel_lease_stop_before_expiry_secs: 8,
        ..Default::default()
    };
    cfg.validate_live_canary(true).unwrap();
    cfg
}

pub(super) fn test_dir(tag: &str) -> PathBuf {
    let id = uuid::Uuid::new_v4();
    let dir = env::temp_dir().join(format!("arht_suite_{id}_{tag}"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Full-capacity Arcus IP bucket holding exactly `tokens` at `at_ms`.
pub(super) fn drained_ip_bucket(tokens: u32, at_ms: u64) -> IpReadBucketGuard {
    let mut bucket = IpReadBucketGuard::default();
    assert!(
        bucket
            .try_acquire(at_ms, bucket.capacity() - tokens)
            .is_allowed()
    );
    bucket
}

pub(super) fn due_books(at_ms: u64) -> (VenueBook, VenueBook) {
    let arc_book = VenueBook {
        bid_px: 99.98,
        ask_px: 100.02,
        bid_sz: 5.0,
        ask_sz: 5.0,
        source_ms: at_ms,
        receipt_ms: at_ms,
    };
    let rh_book = VenueBook {
        bid_px: 99.99,
        ask_px: 100.01,
        bid_sz: 5.0,
        ask_sz: 5.0,
        source_ms: at_ms,
        receipt_ms: at_ms,
    };
    (arc_book, rh_book)
}

pub(super) fn open_pending_cancel_oms(cid: &str, oid: &str, created_ms: u64) -> ArcusMakerOms {
    let mut oms = ArcusMakerOms::new();
    oms.on_place_submit(MakerPlaceSubmit {
        order_seq: 1,
        side: OrderSide::Buy,
        client_id: cid.to_owned(),
        intent_id: cid.to_owned(),
        price: 100.0,
        qty: 1.0,
        now_ms: created_ms,
    });
    oms.on_place_receipt(1, 202, Some(oid.to_owned()), "ACK");
    oms.request_cancel(1, created_ms);
    oms
}

pub(super) fn default_loop_opts() -> CanaryLoopOptions {
    CanaryLoopOptions::default()
}
