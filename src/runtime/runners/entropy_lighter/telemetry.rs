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

fn valid_bbo(book: &NormalizedLegBook) -> bool {
    book.bid_px > Decimal::ZERO
        && book.ask_px > book.bid_px
        && book.bid_sz > Decimal::ZERO
        && book.ask_sz > Decimal::ZERO
}

fn book_mid(book: &NormalizedLegBook) -> Option<Decimal> {
    if !valid_bbo(book) {
        return None;
    }
    let half_spread = book
        .ask_px
        .checked_sub(book.bid_px)?
        .checked_div(Decimal::TWO)?;
    book.bid_px.checked_add(half_spread)
}

#[derive(Debug, Default)]
struct QuoteProgress {
    source_ms: u64,
    receipt_ms: u64,
    frozen_polls: u32,
}

#[derive(Clone, Copy)]
struct ObservedMid {
    mid: Decimal,
    source_ms: u64,
    receipt_ms: u64,
}

impl QuoteProgress {
    fn observe<'a>(
        &mut self,
        book: Option<&'a NormalizedLegBook>,
        now_ms: u64,
    ) -> Option<&'a NormalizedLegBook> {
        let book = book?;
        // Invalid clocks cannot advance the high water and suppress later healthy samples.
        if book.source_ms == 0 || book.source_ms > book.receipt_ms || book.receipt_ms > now_ms {
            return None;
        }
        if !valid_bbo(book) {
            return None;
        }
        if book.receipt_ms <= self.receipt_ms || book.source_ms <= self.source_ms {
            self.frozen_polls = self.frozen_polls.saturating_add(1);
        } else {
            self.frozen_polls = 0;
        }
        if book.receipt_ms < self.receipt_ms || book.source_ms < self.source_ms {
            return None;
        }
        self.source_ms = book.source_ms;
        self.receipt_ms = book.receipt_ms;
        Some(book)
    }
}

impl ObservedMid {
    fn from_book(book: &NormalizedLegBook) -> Option<Self> {
        Some(Self {
            mid: book_mid(book)?,
            source_ms: book.source_ms,
            receipt_ms: book.receipt_ms,
        })
    }
}

/// Signed relative price change `(target - ref) / ref` in bps aligned with `is_buy`
/// (`+` means `target > ref` for buys, `target < ref` for sells).
pub(crate) fn signed_markout_bps(is_buy: bool, ref_px: Decimal, target_px: Decimal) -> Option<f64> {
    if ref_px <= Decimal::ZERO || target_px <= Decimal::ZERO {
        return None;
    }
    let raw = target_px
        .checked_sub(ref_px)?
        .checked_div(ref_px)?
        .checked_mul(Decimal::from(10_000))?;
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
    #[serde(with = "rust_decimal::serde::str_option")]
    pub(crate) decision_mid_e: Option<Decimal>,
    #[serde(with = "rust_decimal::serde::str_option")]
    pub(crate) decision_mid_l: Option<Decimal>,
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
    primary_quotes: QuoteProgress,
    lighter_quotes: QuoteProgress,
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
    pub(crate) decision_mid_e: Option<Decimal>,
    pub(crate) decision_mid_l: Option<Decimal>,
}

/// Anchor subsecond horizons to a precise venue fill observed by local completion.
/// A seconds-only timestamp can predate the actual fill by almost a full second.
pub(crate) fn resolve_fill_ms(
    local_ms: u64,
    venue_candidate: Option<(u64, &'static str)>,
) -> (u64, &'static str) {
    let Some((venue_ms @ 1_000_000_000_000..10_000_000_000_000, source)) = venue_candidate else {
        return (local_ms, "local");
    };
    if venue_ms < local_ms.saturating_sub(30_000) || venue_ms > local_ms {
        return (local_ms, "local");
    }
    (venue_ms, source)
}

impl PostFillMarkoutTracker {
    pub(in crate::runtime::runners) fn new() -> Self {
        Self {
            pending: VecDeque::with_capacity(MAX_PENDING_MARKOUTS),
            ..Self::default()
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
        let slip = dec_mid.and_then(|mid| signed_slip_vs_mid_bps(seed.is_buy, mid, seed.fill_px));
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
        l_book: Option<&NormalizedLegBook>,
        path: Option<&PathBuf>,
    ) {
        let primary = self.primary_quotes.observe(Some(e_book), now_ms);
        let lighter = self.lighter_quotes.observe(l_book, now_ms);
        if self.pending.is_empty() {
            return;
        }
        let primary = primary.and_then(ObservedMid::from_book);
        let lighter = lighter.and_then(ObservedMid::from_book);
        self.pending.retain_mut(|item| {
            for (idx, &horizon_ms) in MARKOUT_HORIZONS_MS.iter().enumerate() {
                let target_ms = item.rec.fill_ms.saturating_add(horizon_ms);
                let max_ok_ms = target_ms.saturating_add(MARKOUT_MAX_OVERSHOOT_MS[idx]);
                // observe() already verified source <= receipt <= now. Both ends of
                // this interval must fit the horizon, including the time we saw the mark.
                if now_ms > max_ok_ms {
                    continue;
                }
                if !item.hl_done[idx]
                    && let Some(mark) = primary.filter(|quote| quote.source_ms >= target_ms)
                    && let Some(hl_mk) =
                        signed_markout_bps(item.rec.is_buy, item.rec.fill_px, mark.mid)
                {
                    item.hl_done[idx] = true;
                    item.rec.hl_sample_ages_ms[idx] = Some(mark.receipt_ms - item.rec.fill_ms);
                    item.rec.hl_drift_from_decision_bps[idx] = item
                        .rec
                        .decision_mid_e
                        .and_then(|mid| signed_markout_bps(item.rec.is_buy, mid, mark.mid));
                    match idx {
                        0 => item.rec.hl_markout_250ms_bps = Some(hl_mk),
                        1 => item.rec.hl_markout_500ms_bps = Some(hl_mk),
                        _ => item.rec.hl_markout_1000ms_bps = Some(hl_mk),
                    }
                }
                if !item.lt_done[idx]
                    && let Some(mark) = lighter.filter(|quote| quote.source_ms >= target_ms)
                    && let Some(lt_mk) =
                        signed_markout_bps(item.rec.is_buy, item.rec.fill_px, mark.mid)
                {
                    item.lt_done[idx] = true;
                    item.rec.lt_sample_ages_ms[idx] = Some(mark.receipt_ms - item.rec.fill_ms);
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
                            && (self.primary_quotes.frozen_polls >= 2
                                || e_book.source_ms.min(e_book.receipt_ms)
                                    < item.rec.fill_ms.saturating_add(MARKOUT_HORIZONS_MS[idx]))
                    });
                    let l_stalled = (0..3).any(|idx| {
                        !item.lt_done[idx]
                            && (l_book.is_some_and(|book| {
                                self.lighter_quotes.frozen_polls >= 2
                                    || book.source_ms.min(book.receipt_ms)
                                        < item.rec.fill_ms.saturating_add(MARKOUT_HORIZONS_MS[idx])
                            }))
                    });
                    item.rec.unsamplable_frozen = e_stalled || l_stalled;
                }
                emit_markout_record(path.map(PathBuf::as_path), &item.rec);
                false
            } else {
                true
            }
        });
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
mod tests;
