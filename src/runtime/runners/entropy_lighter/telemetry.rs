//! Low-overhead execution latency and zero-REST SHM post-fill markout telemetry.

use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::sequential_basis::{EntropyLighterConfig, SequentialLeg};
use aleph_domain::{LatencyStage, LatencyTrace};
use aleph_exec::OmsTimeInForce;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::Serialize;
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

const MAX_PENDING_MARKOUTS: usize = 64;
const MARKOUT_HORIZONS_MS: [u64; 3] = [250, 500, 1000];
const MARKOUT_MAX_OVERSHOOT_MS: [u64; 3] = [250, 500, 1000];
const MARKOUT_EXPIRY_MS: u64 = 5_000;

pub(in crate::runtime::runners) struct OrderLatencyLog<'a> {
    pub(in crate::runtime::runners) venue: &'a str,
    pub(in crate::runtime::runners) network: &'a str,
    pub(in crate::runtime::runners) transport: &'a str,
    pub(in crate::runtime::runners) tif: OmsTimeInForce,
    pub(in crate::runtime::runners) reduce_only: bool,
    pub(in crate::runtime::runners) is_buy: bool,
    pub(in crate::runtime::runners) trace: &'a LatencyTrace,
    pub(in crate::runtime::runners) ack_to_terminal_ns: Option<u64>,
    pub(in crate::runtime::runners) terminal_proven: bool,
}

pub(in crate::runtime::runners) fn emit_order_latency(log: OrderLatencyLog<'_>) {
    tracing::info!(
        venue = log.venue,
        network = log.network,
        transport = log.transport,
        clock_domain = "monotonic_delta",
        tif = ?log.tif,
        reduce_only = log.reduce_only,
        is_buy = log.is_buy,
        risk_to_signed_ns = log
            .trace
            .stage_delta_ns(LatencyStage::RiskAdmitted, LatencyStage::Signed),
        signed_to_submit_ns = log
            .trace
            .stage_delta_ns(LatencyStage::Signed, LatencyStage::WireSent),
        submit_to_ack_ns = log
            .trace
            .stage_delta_ns(LatencyStage::WireSent, LatencyStage::VenueAck),
        ack_to_terminal_ns = log.ack_to_terminal_ns,
        terminal_proven = log.terminal_proven,
        "track02_order_latency"
    );
}

#[allow(clippy::too_many_arguments)]
pub(in crate::runtime::runners) fn emit_canary_heartbeat(
    hl_coin: &str,
    hl_eq: f64,
    lt_eq: f64,
    inv_entropy: Decimal,
    inv_lighter: Decimal,
    e_bid: Decimal,
    e_ask: Decimal,
    l_bid: Decimal,
    l_ask: Decimal,
    shm_verified: bool,
) {
    tracing::info!(
        hl_coin,
        hl_eq,
        lt_eq,
        inv_entropy = %inv_entropy,
        inv_lighter = %inv_lighter,
        e_bid = %e_bid,
        e_ask = %e_ask,
        l_bid = %l_bid,
        l_ask = %l_ask,
        shm_verified,
        "live canary heartbeat"
    );
}

/// Derive a per-symbol markout path alongside `is_telemetry_path` so concurrent multi-symbol
/// runners writing into one state directory never interleave rows into a shared file.
pub(in crate::runtime::runners) fn markout_telemetry_path(
    is_path: Option<&PathBuf>,
) -> Option<PathBuf> {
    let p = is_path?;
    let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
    if name == "is_telemetry.ndjson" {
        return Some(p.with_file_name("markout_telemetry.ndjson"));
    }
    let stem = p
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("telemetry");
    let base = stem.strip_suffix("_is").unwrap_or(stem);
    let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("ndjson");
    Some(p.with_file_name(format!("{base}_markout.{ext}")))
}

pub(crate) fn book_mid(book: &NormalizedLegBook) -> Decimal {
    (book.bid_px + book.ask_px) * Decimal::new(5, 1)
}

/// Signed relative price change `(target - ref) / ref` in bps aligned with `is_buy`
/// (`+` means `target > ref` for buys, `target < ref` for sells).
pub(crate) fn signed_markout_bps(is_buy: bool, ref_px: Decimal, target_px: Decimal) -> Option<f64> {
    if ref_px <= Decimal::ZERO || target_px <= Decimal::ZERO {
        return None;
    }
    let raw = ((target_px - ref_px) / ref_px) * Decimal::from(10_000);
    let bps = raw.to_f64().filter(|v| v.is_finite())?;
    Some(if is_buy { bps } else { -bps })
}

/// Signed execution slippage vs decision mid: positive means filled at a worse price than
/// `decision_mid` (higher for buys, lower for sells).
fn signed_slip_vs_mid_bps(is_buy: bool, decision_mid: Decimal, fill_px: Decimal) -> Option<f64> {
    signed_markout_bps(is_buy, decision_mid, fill_px)
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PostFillMarkoutRecord {
    pub(crate) hl_coin: String,
    pub(crate) lighter_market_id: i64,
    pub(crate) client_id: String,
    pub(crate) leg: SequentialLeg,
    pub(crate) is_buy: bool,
    pub(crate) reduce_only: bool,
    pub(crate) fill_ms: u64,
    pub(crate) fill_ms_source: String,
    #[serde(with = "rust_decimal::serde::str")]
    pub(crate) fill_px: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub(crate) decision_mid_e: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub(crate) decision_mid_l: Decimal,
    pub(crate) slip_vs_decision_mid_bps: Option<f64>,
    pub(crate) hl_markout_250ms_bps: Option<f64>,
    pub(crate) hl_markout_500ms_bps: Option<f64>,
    pub(crate) hl_markout_1000ms_bps: Option<f64>,
    pub(crate) lt_markout_250ms_bps: Option<f64>,
    pub(crate) lt_markout_500ms_bps: Option<f64>,
    pub(crate) lt_markout_1000ms_bps: Option<f64>,
    pub(crate) hl_drift_from_decision_bps: [Option<f64>; 3],
    pub(crate) hl_sample_ages_ms: [Option<u64>; 3],
    pub(crate) lt_sample_ages_ms: [Option<u64>; 3],
    pub(crate) expired_incomplete: bool,
    pub(crate) unsamplable_frozen: bool,
}

#[derive(Debug, Clone)]
struct PendingMarkout {
    rec: PostFillMarkoutRecord,
    hl_done: [bool; 3],
    lt_done: [bool; 3],
}

impl PendingMarkout {
    fn is_complete(&self) -> bool {
        self.hl_done.iter().all(|&d| d) && self.lt_done.iter().all(|&d| d)
    }
}

#[derive(Debug, Default)]
pub(in crate::runtime::runners) struct PostFillMarkoutTracker {
    pending: VecDeque<PendingMarkout>,
    last_e_receipt_ms: Option<u64>,
    e_frozen_polls: u32,
    last_l_receipt_ms: Option<u64>,
    l_frozen_polls: u32,
    venue_fill_ms_hits: u64,
    local_fill_ms_fallbacks: u64,
}

pub(crate) struct FillMarkoutSeed<'a> {
    pub(crate) hl_coin: &'a str,
    pub(crate) lighter_market_id: i64,
    pub(crate) client_id: &'a str,
    pub(crate) leg: SequentialLeg,
    pub(crate) is_buy: bool,
    pub(crate) reduce_only: bool,
    pub(crate) fill_ms: u64,
    pub(crate) fill_ms_source: &'static str,
    pub(crate) fill_px: Decimal,
    pub(crate) decision_mid_e: Decimal,
    pub(crate) decision_mid_l: Decimal,
}

/// Normalize a venue timestamp (`s`, `ms`, or `us`) to Unix ms and fall back to `(local_ms, "local")`
/// when absent or outside `[local_ms - 30s, local_ms + 5s]`.
pub(crate) fn resolve_fill_ms(
    local_ms: u64,
    venue_candidate: Option<(u64, &'static str)>,
) -> (u64, &'static str) {
    let Some((raw_ts, source)) = venue_candidate else {
        return (local_ms, "local");
    };
    let venue_ms = match raw_ts {
        1_000_000_000..10_000_000_000 => raw_ts.saturating_mul(1_000),
        1_000_000_000_000..10_000_000_000_000 => raw_ts,
        1_000_000_000_000_000..10_000_000_000_000_000 => raw_ts / 1_000,
        _ => return (local_ms, "local"),
    };
    if venue_ms < local_ms.saturating_sub(30_000) || venue_ms > local_ms.saturating_add(5_000) {
        return (local_ms, "local");
    }
    (venue_ms, source)
}

impl PostFillMarkoutTracker {
    pub(in crate::runtime::runners) fn new() -> Self {
        Self {
            pending: VecDeque::with_capacity(MAX_PENDING_MARKOUTS),
            last_e_receipt_ms: None,
            e_frozen_polls: 0,
            last_l_receipt_ms: None,
            l_frozen_polls: 0,
            venue_fill_ms_hits: 0,
            local_fill_ms_fallbacks: 0,
        }
    }

    pub(in crate::runtime::runners) fn fill_ms_hit_stats(&self) -> (u64, u64) {
        (self.venue_fill_ms_hits, self.local_fill_ms_fallbacks)
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::runtime::runners) fn record_if_filled(
        &mut self,
        cfg: &EntropyLighterConfig,
        client_id: &str,
        leg: SequentialLeg,
        is_buy: bool,
        reduce_only: bool,
        fill_ms: u64,
        filled_qty: Decimal,
        avg_px: Decimal,
        e_book: &NormalizedLegBook,
        l_book: &NormalizedLegBook,
        path: Option<&PathBuf>,
    ) {
        self.record_if_filled_with_venue(
            cfg,
            client_id,
            leg,
            is_buy,
            reduce_only,
            fill_ms,
            None,
            filled_qty,
            avg_px,
            e_book,
            l_book,
            path,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::runtime::runners) fn record_if_filled_with_venue(
        &mut self,
        cfg: &EntropyLighterConfig,
        client_id: &str,
        leg: SequentialLeg,
        is_buy: bool,
        reduce_only: bool,
        local_fill_ms: u64,
        venue_fill_ms: Option<(u64, &'static str)>,
        filled_qty: Decimal,
        avg_px: Decimal,
        e_book: &NormalizedLegBook,
        l_book: &NormalizedLegBook,
        path: Option<&PathBuf>,
    ) {
        if filled_qty > Decimal::ZERO && avg_px > Decimal::ZERO {
            let (fill_ms, fill_ms_source) = resolve_fill_ms(local_fill_ms, venue_fill_ms);
            self.record_fill(
                FillMarkoutSeed {
                    hl_coin: &cfg.hl_coin,
                    lighter_market_id: cfg.lighter_market_id,
                    client_id,
                    leg,
                    is_buy,
                    reduce_only,
                    fill_ms,
                    fill_ms_source,
                    fill_px: avg_px,
                    decision_mid_e: book_mid(e_book),
                    decision_mid_l: book_mid(l_book),
                },
                path,
            );
        }
    }

    pub(crate) fn record_fill(&mut self, seed: FillMarkoutSeed<'_>, path: Option<&PathBuf>) {
        if seed.fill_px <= Decimal::ZERO {
            return;
        }
        if seed.fill_ms_source == "local" {
            self.local_fill_ms_fallbacks = self.local_fill_ms_fallbacks.saturating_add(1);
        } else {
            self.venue_fill_ms_hits = self.venue_fill_ms_hits.saturating_add(1);
        }
        if self.pending.len() >= MAX_PENDING_MARKOUTS
            && let Some(mut evicted) = self.pending.pop_front()
        {
            evicted.rec.expired_incomplete = !evicted.is_complete();
            emit_markout_record(path.map(PathBuf::as_path), &evicted.rec);
        }
        let dec_mid = match seed.leg {
            SequentialLeg::Entropy => seed.decision_mid_e,
            SequentialLeg::Lighter => seed.decision_mid_l,
        };
        let slip = signed_slip_vs_mid_bps(seed.is_buy, dec_mid, seed.fill_px);
        self.pending.push_back(PendingMarkout {
            rec: PostFillMarkoutRecord {
                hl_coin: seed.hl_coin.to_owned(),
                lighter_market_id: seed.lighter_market_id,
                client_id: seed.client_id.to_owned(),
                leg: seed.leg,
                is_buy: seed.is_buy,
                reduce_only: seed.reduce_only,
                fill_ms: seed.fill_ms,
                fill_ms_source: seed.fill_ms_source.to_owned(),
                fill_px: seed.fill_px,
                decision_mid_e: seed.decision_mid_e,
                decision_mid_l: seed.decision_mid_l,
                slip_vs_decision_mid_bps: slip,
                hl_markout_250ms_bps: None,
                hl_markout_500ms_bps: None,
                hl_markout_1000ms_bps: None,
                lt_markout_250ms_bps: None,
                lt_markout_500ms_bps: None,
                lt_markout_1000ms_bps: None,
                hl_drift_from_decision_bps: [None; 3],
                hl_sample_ages_ms: [None; 3],
                lt_sample_ages_ms: [None; 3],
                expired_incomplete: false,
                unsamplable_frozen: false,
            },
            hl_done: [false; 3],
            lt_done: [false; 3],
        });
    }

    pub(in crate::runtime::runners) fn poll_and_emit(
        &mut self,
        now_ms: u64,
        e_book: &NormalizedLegBook,
        l_book: &NormalizedLegBook,
        path: Option<&PathBuf>,
    ) {
        if self
            .last_e_receipt_ms
            .is_some_and(|prev| e_book.receipt_ms <= prev)
        {
            self.e_frozen_polls = self.e_frozen_polls.saturating_add(1);
        } else {
            self.e_frozen_polls = 0;
            self.last_e_receipt_ms = Some(e_book.receipt_ms);
        }
        if self
            .last_l_receipt_ms
            .is_some_and(|prev| l_book.receipt_ms <= prev)
        {
            self.l_frozen_polls = self.l_frozen_polls.saturating_add(1);
        } else {
            self.l_frozen_polls = 0;
            self.last_l_receipt_ms = Some(l_book.receipt_ms);
        }
        if self.pending.is_empty() {
            return;
        }
        let hl_mid = book_mid(e_book);
        let lt_mid = book_mid(l_book);
        let mut remaining = VecDeque::with_capacity(self.pending.len());
        while let Some(mut item) = self.pending.pop_front() {
            for (idx, &horizon_ms) in MARKOUT_HORIZONS_MS.iter().enumerate() {
                let target_ms = item.rec.fill_ms.saturating_add(horizon_ms);
                let max_ok_ms = target_ms.saturating_add(MARKOUT_MAX_OVERSHOOT_MS[idx]);
                if !item.hl_done[idx]
                    && e_book.receipt_ms >= target_ms
                    && e_book.receipt_ms <= max_ok_ms
                    && let Some(hl_mk) =
                        signed_markout_bps(item.rec.is_buy, item.rec.fill_px, hl_mid)
                {
                    item.hl_done[idx] = true;
                    item.rec.hl_sample_ages_ms[idx] =
                        Some(e_book.receipt_ms.saturating_sub(item.rec.fill_ms));
                    item.rec.hl_drift_from_decision_bps[idx] =
                        signed_markout_bps(item.rec.is_buy, item.rec.decision_mid_e, hl_mid);
                    match idx {
                        0 => item.rec.hl_markout_250ms_bps = Some(hl_mk),
                        1 => item.rec.hl_markout_500ms_bps = Some(hl_mk),
                        _ => item.rec.hl_markout_1000ms_bps = Some(hl_mk),
                    }
                }
                if !item.lt_done[idx]
                    && l_book.receipt_ms >= target_ms
                    && l_book.receipt_ms <= max_ok_ms
                    && let Some(lt_mk) =
                        signed_markout_bps(item.rec.is_buy, item.rec.fill_px, lt_mid)
                {
                    item.lt_done[idx] = true;
                    item.rec.lt_sample_ages_ms[idx] =
                        Some(l_book.receipt_ms.saturating_sub(item.rec.fill_ms));
                    match idx {
                        0 => item.rec.lt_markout_250ms_bps = Some(lt_mk),
                        1 => item.rec.lt_markout_500ms_bps = Some(lt_mk),
                        _ => item.rec.lt_markout_1000ms_bps = Some(lt_mk),
                    }
                }
            }
            let complete = item.is_complete();
            let elapsed = now_ms.saturating_sub(item.rec.fill_ms);
            if complete || elapsed >= MARKOUT_EXPIRY_MS {
                item.rec.expired_incomplete = !complete;
                if !complete {
                    let e_stalled = (0..3).any(|idx| {
                        !item.hl_done[idx]
                            && (self.e_frozen_polls >= 2
                                || e_book.receipt_ms
                                    < item.rec.fill_ms.saturating_add(MARKOUT_HORIZONS_MS[idx]))
                    });
                    let l_stalled = (0..3).any(|idx| {
                        !item.lt_done[idx]
                            && (self.l_frozen_polls >= 2
                                || l_book.receipt_ms
                                    < item.rec.fill_ms.saturating_add(MARKOUT_HORIZONS_MS[idx]))
                    });
                    item.rec.unsamplable_frozen = e_stalled || l_stalled;
                }
                emit_markout_record(path.map(PathBuf::as_path), &item.rec);
            } else {
                remaining.push_back(item);
            }
        }
        self.pending = remaining;
    }

    pub(in crate::runtime::runners) fn flush_all(&mut self, path: Option<&PathBuf>) {
        while let Some(mut item) = self.pending.pop_front() {
            item.rec.expired_incomplete = !item.is_complete();
            emit_markout_record(path.map(PathBuf::as_path), &item.rec);
        }
        let (venue_hits, local_fallbacks) = self.fill_ms_hit_stats();
        if venue_hits > 0 || local_fallbacks > 0 {
            tracing::info!(
                venue_hits,
                local_fallbacks,
                "track02_post_fill_markout_timing_summary"
            );
        }
    }

    #[cfg(test)]
    pub(crate) fn pending_len(&self) -> usize {
        self.pending.len()
    }
}

fn emit_markout_record(path: Option<&Path>, rec: &PostFillMarkoutRecord) {
    tracing::info!(
        hl_coin = %rec.hl_coin,
        lighter_market_id = rec.lighter_market_id,
        client_id = %rec.client_id,
        leg = ?rec.leg,
        is_buy = rec.is_buy,
        reduce_only = rec.reduce_only,
        fill_ms_source = %rec.fill_ms_source,
        slip_vs_decision_mid_bps = ?rec.slip_vs_decision_mid_bps,
        hl_mk_250_bps = ?rec.hl_markout_250ms_bps,
        hl_mk_500_bps = ?rec.hl_markout_500ms_bps,
        hl_mk_1000_bps = ?rec.hl_markout_1000ms_bps,
        expired_incomplete = rec.expired_incomplete,
        unsamplable_frozen = rec.unsamplable_frozen,
        "track02_post_fill_markout"
    );
    let Some(p) = path else {
        return;
    };
    if let Some(parent) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(line) = serde_json::to_string(rec)
        && let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p)
    {
        let _ = writeln!(f, "{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_book(bid: i64, ask: i64, scale: u32, ts_ms: u64) -> NormalizedLegBook {
        let bid_px = Decimal::new(bid, scale);
        let ask_px = Decimal::new(ask, scale);
        NormalizedLegBook {
            source_ms: ts_ms,
            receipt_ms: ts_ms,
            bid_px,
            bid_sz: Decimal::new(1, 0),
            ask_px,
            ask_sz: Decimal::new(1, 0),
            bids: vec![(bid_px, Decimal::new(1, 0))],
            asks: vec![(ask_px, Decimal::new(1, 0))],
        }
    }

    fn test_seed(client_id: &str, fill_ms: u64, fill_px_c: i64) -> FillMarkoutSeed<'_> {
        FillMarkoutSeed {
            hl_coin: "xyz:NVDA",
            lighter_market_id: 110,
            client_id,
            leg: SequentialLeg::Entropy,
            is_buy: true,
            reduce_only: false,
            fill_ms,
            fill_ms_source: "local",
            fill_px: Decimal::new(fill_px_c, 2),
            decision_mid_e: Decimal::new(10_000, 2),
            decision_mid_l: Decimal::new(10_000, 2),
        }
    }

    #[test]
    fn markout_telemetry_path_preserves_multi_symbol_stems() {
        assert_eq!(
            markout_telemetry_path(Some(&PathBuf::from("/var/lib/is_telemetry.ndjson"))),
            Some(PathBuf::from("/var/lib/markout_telemetry.ndjson"))
        );
        assert_eq!(
            markout_telemetry_path(Some(&PathBuf::from("state/xyz_nvda_is.ndjson"))),
            Some(PathBuf::from("state/xyz_nvda_markout.ndjson"))
        );
        assert_eq!(
            markout_telemetry_path(Some(&PathBuf::from("state/xyz_meta_is.ndjson"))),
            Some(PathBuf::from("state/xyz_meta_markout.ndjson"))
        );
        assert_eq!(
            markout_telemetry_path(Some(&PathBuf::from("state/custom.jsonl"))),
            Some(PathBuf::from("state/custom_markout.jsonl"))
        );
        assert_eq!(markout_telemetry_path(None), None);
    }

    #[test]
    fn markout_tracker_captures_horizons_and_writes_stem_ndjson() {
        let dir = std::env::temp_dir().join(format!("aleph-el-mk-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let is_path = dir.join("xyz_nvda_is.ndjson");
        let mk_path = markout_telemetry_path(Some(&is_path)).unwrap();
        assert_eq!(mk_path, dir.join("xyz_nvda_markout.ndjson"));

        let mut tracker = PostFillMarkoutTracker::new();
        let mut s = test_seed("0x0001", 10_000, 10_000);
        s.reduce_only = true;
        s.decision_mid_e = Decimal::new(9_995, 2);
        tracker.record_fill(s, Some(&mk_path));
        assert_eq!(tracker.pending_len(), 1);

        // Stale SHM (receipt_ms < fill_ms + 250) must NOT pollute +250ms bucket.
        tracker.poll_and_emit(
            10_260,
            &mk_book(10_050, 10_052, 2, 10_100),
            &mk_book(10_050, 10_052, 2, 10_100),
            Some(&mk_path),
        );
        assert_eq!(tracker.pending_len(), 1);

        // +250ms fresh receipt: HL mid 100.10 (+10 bps), LT mid 100.05 (+5 bps)
        tracker.poll_and_emit(
            10_260,
            &mk_book(10_009, 10_011, 2, 10_250),
            &mk_book(10_004, 10_006, 2, 10_255),
            Some(&mk_path),
        );
        tracker.poll_and_emit(
            10_520,
            &mk_book(9_989, 9_991, 2, 10_520),
            &mk_book(9_999, 10_001, 2, 10_520),
            Some(&mk_path),
        );
        tracker.poll_and_emit(
            11_010,
            &mk_book(10_019, 10_021, 2, 11_010),
            &mk_book(10_019, 10_021, 2, 11_010),
            Some(&mk_path),
        );
        assert_eq!(tracker.pending_len(), 0);

        let raw = fs::read_to_string(&mk_path).unwrap();
        let val: serde_json::Value = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(val["hl_coin"], "xyz:NVDA");
        assert_eq!(val["lighter_market_id"], 110);
        assert_eq!(val["client_id"], "0x0001");
        assert_eq!(val["expired_incomplete"], false);
        assert!((val["hl_markout_250ms_bps"].as_f64().unwrap() - 10.0).abs() < 1e-6);
        assert!((val["hl_markout_500ms_bps"].as_f64().unwrap() + 10.0).abs() < 1e-6);
        assert!((val["hl_markout_1000ms_bps"].as_f64().unwrap() - 20.0).abs() < 1e-6);
        assert!((val["slip_vs_decision_mid_bps"].as_f64().unwrap() - 5.00250125).abs() < 1e-4);
        assert_eq!(val["hl_sample_ages_ms"][0], 250);
        assert_eq!(val["lt_sample_ages_ms"][0], 255);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn markout_tracker_stale_expiry_eviction_and_shutdown_flush_emit_incomplete() {
        let dir = std::env::temp_dir().join(format!("aleph-el-mk-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let mk_path = dir.join("markout_telemetry.ndjson");
        let mut tracker = PostFillMarkoutTracker::new();

        for idx in 0..(MAX_PENDING_MARKOUTS + 2) {
            let cid = format!("cid-{idx}");
            let mut s = test_seed(&cid, 1_000, 9_990);
            (s.is_buy, s.reduce_only) = (false, true);
            tracker.record_fill(s, Some(&mk_path));
        }
        assert_eq!(tracker.pending_len(), MAX_PENDING_MARKOUTS);

        // Frozen SHM books (receipt_ms=1050 < 1250) past MARKOUT_EXPIRY_MS flush incomplete.
        tracker.poll_and_emit(
            6_000,
            &mk_book(9_979, 9_981, 2, 1_050),
            &mk_book(9_979, 9_981, 2, 1_050),
            Some(&mk_path),
        );
        assert_eq!(tracker.pending_len(), 0);

        // Overshoot guard: a single jump to fill_ms+1500 fills only +1000ms, never +250/+500ms,
        // and shutdown flush_all emits the remaining pending entry as incomplete.
        let mut s = test_seed("cid-late", 10_000, 50_000);
        (s.hl_coin, s.lighter_market_id, s.leg) = ("xyz:META", 117, SequentialLeg::Lighter);
        (s.decision_mid_e, s.decision_mid_l) = (Decimal::new(50_000, 2), Decimal::new(50_000, 2));
        tracker.record_fill(s, Some(&mk_path));
        tracker.poll_and_emit(
            11_500,
            &mk_book(50_009, 50_011, 2, 11_500),
            &mk_book(50_009, 50_011, 2, 11_500),
            Some(&mk_path),
        );
        assert_eq!(tracker.pending_len(), 1);
        tracker.flush_all(Some(&mk_path));
        assert_eq!(tracker.pending_len(), 0);

        let lines: Vec<serde_json::Value> = fs::read_to_string(&mk_path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), MAX_PENDING_MARKOUTS + 3);
        assert_eq!(lines[0]["client_id"], "cid-0");
        assert_eq!(lines[0]["expired_incomplete"], true);
        let frozen = &lines[2];
        assert_eq!(frozen["expired_incomplete"], true);
        assert!(frozen["hl_markout_250ms_bps"].is_null());
        assert!(frozen["hl_markout_1000ms_bps"].is_null());
        let late = lines.last().unwrap();
        assert_eq!(late["hl_coin"], "xyz:META");
        assert_eq!(late["expired_incomplete"], true);
        assert!(late["hl_markout_250ms_bps"].is_null());
        assert!(late["hl_markout_500ms_bps"].is_null());
        assert!((late["hl_markout_1000ms_bps"].as_f64().unwrap() - 2.0).abs() < 1e-6);
        assert_eq!(late["unsamplable_frozen"], false);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn markout_retries_invalid_mid_within_window_and_flags_frozen_expiry() {
        let dir = std::env::temp_dir().join(format!("aleph-el-mk-retry-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let mk_path = dir.join("markout.ndjson");
        let mut tracker = PostFillMarkoutTracker::new();

        tracker.record_fill(test_seed("cid-retry", 1_000, 10_000), Some(&mk_path));
        // First in-window sample has zero mid -> must NOT lock hl_done[0] = true.
        tracker.poll_and_emit(
            1_250,
            &mk_book(0, 0, 2, 1_250),
            &mk_book(10_004, 10_006, 2, 1_250),
            Some(&mk_path),
        );
        // Subsequent valid sample still inside +250ms overshoot window recovers +250ms markout.
        tracker.poll_and_emit(
            1_300,
            &mk_book(10_009, 10_011, 2, 1_300),
            &mk_book(10_004, 10_006, 2, 1_300),
            Some(&mk_path),
        );
        tracker.poll_and_emit(
            1_500,
            &mk_book(10_019, 10_021, 2, 1_500),
            &mk_book(10_019, 10_021, 2, 1_500),
            Some(&mk_path),
        );
        tracker.poll_and_emit(
            2_000,
            &mk_book(10_029, 10_031, 2, 2_000),
            &mk_book(10_029, 10_031, 2, 2_000),
            Some(&mk_path),
        );
        assert_eq!(tracker.pending_len(), 0);

        // Frozen receipt_ms across polls past expiry sets unsamplable_frozen = true.
        tracker.record_fill(test_seed("cid-frozen", 10_000, 10_000), Some(&mk_path));
        for now_ms in [10_250, 12_000, 15_500] {
            tracker.poll_and_emit(
                now_ms,
                &mk_book(10_000, 10_002, 2, 10_050),
                &mk_book(10_000, 10_002, 2, 10_050),
                Some(&mk_path),
            );
        }
        assert_eq!(tracker.pending_len(), 0);

        let lines: Vec<serde_json::Value> = fs::read_to_string(&mk_path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["client_id"], "cid-retry");
        assert_eq!(lines[0]["expired_incomplete"], false);
        assert_eq!(lines[0]["unsamplable_frozen"], false);
        assert!((lines[0]["hl_markout_250ms_bps"].as_f64().unwrap() - 10.0).abs() < 1e-6);
        assert_eq!(lines[0]["hl_sample_ages_ms"][0], 300);

        assert_eq!(lines[1]["client_id"], "cid-frozen");
        assert_eq!(lines[1]["expired_incomplete"], true);
        assert_eq!(lines[1]["unsamplable_frozen"], true);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_fill_ms_normalizes_units_and_tracks_hit_rate() {
        let local_ms = 1_795_900_005_000_u64;
        assert_eq!(resolve_fill_ms(local_ms, None), (local_ms, "local"));
        assert_eq!(
            resolve_fill_ms(local_ms, Some((1_795_900_004, "s"))),
            (1_795_900_004_000, "s")
        );
        assert_eq!(
            resolve_fill_ms(local_ms, Some((1_795_900_004_123_456, "us"))),
            (1_795_900_004_123, "us")
        );
        assert_eq!(
            resolve_fill_ms(local_ms, Some((local_ms - 60_000, "stale"))),
            (local_ms, "local")
        );

        let mut tracker = PostFillMarkoutTracker::new();
        let (cfg, book) = (
            EntropyLighterConfig::default(),
            mk_book(10_000, 10_002, 2, local_ms),
        );
        tracker.record_if_filled_with_venue(
            &cfg,
            "cid-venue",
            SequentialLeg::Entropy,
            true,
            false,
            local_ms,
            Some((local_ms - 150, "hl_ws_user_fill")),
            Decimal::ONE,
            Decimal::new(10_000, 2),
            &book,
            &book,
            None,
        );
        tracker.record_if_filled(
            &cfg,
            "cid-local",
            SequentialLeg::Lighter,
            false,
            true,
            local_ms,
            Decimal::ONE,
            Decimal::new(10_000, 2),
            &book,
            &book,
            None,
        );
        assert_eq!(tracker.fill_ms_hit_stats(), (1, 1));
    }
}
