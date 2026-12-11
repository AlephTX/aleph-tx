//! Compile public market recordings into causal paper replay frames.

mod arrival;
mod arrival_grid;
mod clock;
mod feeds;
mod timing;

use crate::{
    strategy::relative_value::{
        AssetClass, Book, EQUITY_MINUTE_MS, EquitySession, Frame, FundingForecast, FundingPoint,
        FundingSettlement, MarketFrame, Oracle, OracleMode, PairConfig, RelativeValue,
        WitnessedSettlement, validate_funding_guard,
    },
    venues::VenueRegistry,
};
use anyhow::{Context, Result, ensure};
pub use arrival_grid::ArrivalGrid;
pub use clock::{LighterClockAudit, LighterClockPolicy};
use feeds::{ContextTick, LegFeed};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::{
    collections::BTreeMap,
    io::{BufRead, Read, Write},
};
use timing::{CaptureTiming, PreciseClockAudit, TimingHistogram, TimingSummary};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureConfig {
    /// Compile independent local books without asserting settlement parity.
    #[serde(default)]
    pub independent_books: bool,
    /// Validate nanosecond `capture_timing` clocks and ceiling-round `available_wall_ns` to ms.
    #[serde(default)]
    pub precise_times: bool,
    /// Retain the collector's original receipt time on each compiled book.
    #[serde(default)]
    pub preserve_book_receipts: bool,
    pub arrival_grid: Option<ArrivalGrid>,
    #[serde(default)]
    pub require_witness_availability: bool,
    pub pair: PairConfig,
    pub one_way_latency_ms: u64,
    pub trade_from_ms: Option<u64>,
    #[serde(default)]
    pub funding_guard_ms: u64,
    pub sample_ms: u64,
    #[serde(default)]
    pub paper_entries: bool,
    pub legs: [LegConfig; 2],
    pub reference: ReferenceFeed,
    #[serde(default)]
    pub equity_sessions: Vec<EquitySession>,
    #[serde(default)]
    pub settlements: [Vec<FundingSettlement>; 2],
    #[serde(default)]
    pub witnessed_settlements: [Vec<WitnessedSettlement>; 2],
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegConfig {
    pub lighter_market_id: Option<u16>,
    #[serde(with = "rust_decimal::serde::str")]
    pub available_notional: Decimal,
    /// As of the recorded session, reviewed as an external index.
    #[serde(default)]
    pub external_oracle: bool,
    /// The Hyperliquid active context has receipt time only.
    #[serde(default)]
    pub accept_receipt_time_for_oracle: bool,
    #[serde(default)]
    pub use_hyperliquid_snapshots: bool,
    pub hyperliquid_book_mode: Option<HyperliquidBookMode>,
    pub book_mode: Option<BookMode>,
    /// An independently established upper bound on how far the source clock
    /// leads the recorder. Subtract it from every source publication time.
    #[serde(default)]
    pub source_clock_ahead_bound_ms: u64,
    pub lighter_clock: Option<LighterClockPolicy>,
    pub funding: Option<FundingRule>,
    /// Causally archived context for Arcus or BULK book recordings.
    #[serde(default)]
    pub archived_contexts: Vec<ArchivedMarketContext>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchivedMarketContext {
    pub market: String,
    pub available_at_ms: u64,
    pub oracle: Oracle,
    pub forecast: Option<FundingForecast>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BookMode {
    Websocket,
    Snapshot,
    Freshest,
}

pub type HyperliquidBookMode = BookMode;

impl BookMode {
    fn includes(self, snapshot: bool) -> bool {
        match self {
            Self::Websocket => !snapshot,
            Self::Snapshot => snapshot,
            Self::Freshest => true,
        }
    }
}

impl LegConfig {
    fn book_mode(&self, venue: &str) -> BookMode {
        self.book_mode
            .or(self.hyperliquid_book_mode)
            .unwrap_or(if self.use_hyperliquid_snapshots {
                BookMode::Snapshot
            } else if matches!(venue, "arcus" | "bulk") {
                BookMode::Freshest
            } else {
                BookMode::Websocket
            })
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FundingRule {
    #[serde(with = "rust_decimal::serde::str")]
    pub raw_rate_scale: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub uncertainty_bps: Decimal,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReferenceFeed {
    Coinbase {
        product: String,
    },
    External {
        observations: Vec<ReferenceObservation>,
    },
    EquityMinuteBars {
        underlying_id: String,
        publication_delay_ms: u64,
        bars: Vec<EquityMinuteBar>,
    },
    ObservedEquityMinuteBars {
        underlying_id: String,
        bars: Vec<ObservedEquityMinuteBar>,
    },
    Missing,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EquityMinuteBar {
    pub ends_at_ms: u64,
    #[serde(with = "rust_decimal::serde::str")]
    pub close: Decimal,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservedEquityMinuteBar {
    pub ends_at_ms: u64,
    pub available_at_ms: u64,
    #[serde(with = "rust_decimal::serde::str")]
    pub close: Decimal,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReferenceObservation {
    pub available_at_ms: u64,
    pub oracle: Oracle,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record<'a> {
    #[serde(borrow)]
    capture_timing: Option<&'a RawValue>,
    source: String,
    event: String,
    received_at_ms: u64,
    available_at_ms: u64,
    market: Option<String>,
    request_sent_at_ms: Option<u64>,
    #[serde(borrow)]
    payload: Option<&'a RawValue>,
}

#[derive(Debug, Default, Serialize)]
pub struct Coverage {
    pub first_frame_ms: Option<u64>,
    pub last_frame_ms: Option<u64>,
    pub records: usize,
    pub frames: usize,
    pub source_messages: BTreeMap<String, usize>,
    pub disconnects: BTreeMap<String, usize>,
    pub leg_book_updates: [usize; 2],
    pub leg_snapshot_updates: [usize; 2],
    pub leg_fresh_book_frames: [usize; 2],
    pub book_age_at_availability_ms: [TimingSummary; 2],
    pub fresh_book_skew_ms: TimingSummary,
    pub rejected_publications: [usize; 2],
    pub clock_rejections: [usize; 2],
    pub clock_unavailable: [usize; 2],
    pub lighter_clock: [Option<LighterClockAudit>; 2],
    pub lighter_clock_refreshes: usize,
    pub max_rejected_clock_lead_ms: [u64; 2],
    pub lighter_nonce_gaps: [usize; 2],
    pub extended_sequence_gaps: [usize; 2],
    pub extended_index_sequence_gaps: [usize; 2],
    pub fresh_book_pair_frames: usize,
    pub synchronized_book_pair_frames: usize,
    pub fresh_reference_frames: usize,
    pub fresh_venue_oracle_frames: usize,
    pub equity_session_frames: usize,
    pub joined_input_frames: usize,
    pub settlement_records_written: [usize; 2],
    pub witnessed_settlement_records_written: [usize; 2],
    pub paper_entries: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub availability_rule: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture_run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub precise_records: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arrival_grid_ms: Option<u64>,
}

#[derive(Serialize)]
struct Header<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    independent_books: Option<bool>,
    pair: &'a PairConfig,
    one_way_latency_ms: u64,
    trade_from_ms: Option<u64>,
    funding_guard_ms: u64,
}

const MAX_LINE: u64 = 2 * 1024 * 1024;
const MAX_FRAMES: usize = 1_000_000;

fn read_line_bytes(reader: &mut impl BufRead, bytes: &mut Vec<u8>) -> Result<bool> {
    bytes.clear();
    if reader.take(MAX_LINE + 1).read_until(b'\n', bytes)? == 0 {
        return Ok(false);
    }
    ensure!(bytes.len() as u64 <= MAX_LINE, "capture line too large");
    Ok(true)
}

fn line(output: &mut impl Write, value: &impl Serialize) -> Result<()> {
    serde_json::to_writer(&mut *output, value)?;
    output.write_all(b"\n")?;
    Ok(())
}

fn fresh(timestamp: u64, now: u64, age: u64) -> bool {
    timestamp > 0 && now.checked_sub(timestamp).is_some_and(|delta| delta <= age)
}

impl CaptureConfig {
    fn validate(&self, registry: &VenueRegistry) -> Result<()> {
        if self.independent_books {
            ensure!(
                !self.paper_entries,
                "independent books cannot enable pair paper entries"
            );
            self.pair.validate_independent_books(registry)?;
        } else {
            RelativeValue::new(self.pair.clone(), registry)?;
        }
        validate_funding_guard(self.funding_guard_ms, &self.pair.legs)?;
        if let Some(grid) = self.arrival_grid {
            grid.validate()?;
        } else {
            ensure!(
                (100..=60_000).contains(&self.sample_ms),
                "sample_ms must be 100..=60000"
            );
        }
        ensure!(
            self.one_way_latency_ms > 0
                && self.one_way_latency_ms.saturating_mul(2) < self.pair.execution_window_ms,
            "execution window must fit sequential two-leg latency"
        );
        for (i, leg) in self.legs.iter().enumerate() {
            let venue = registry.get(&self.pair.legs[i].venue)?;
            let external_context = matches!(venue.id.as_str(), "arcus" | "bulk" | "extended");
            ensure!(
                (matches!(venue.id.as_str(), "lighter" | "lighter_robinhood")
                    && leg.lighter_market_id.is_some())
                    || ((venue.hyperliquid_dex.is_some() || external_context)
                        && leg.lighter_market_id.is_none()),
                "capture requires supported venue market terms"
            );
            if external_context {
                let native_extended_index = venue.id == "extended" && leg.external_oracle;
                ensure!(
                    (!leg.external_oracle || native_extended_index)
                        && !leg.accept_receipt_time_for_oracle
                        && leg.funding.is_none()
                        && (!native_extended_index || leg.archived_contexts.is_empty()),
                    "external venue context requires archived observations or an explicit Extended index"
                );
                ensure!(
                    !self.paper_entries
                        || native_extended_index
                        || !leg.archived_contexts.is_empty(),
                    "external paper entries require venue context"
                );
            }
            ensure!(
                (external_context || leg.archived_contexts.is_empty())
                    && leg.archived_contexts.windows(2).all(|w| {
                        w[0].available_at_ms < w[1].available_at_ms
                            && w[0].oracle.timestamp_ms <= w[1].oracle.timestamp_ms
                    })
                    && leg.archived_contexts.iter().all(|ctx| {
                        ctx.market == self.pair.legs[i].market
                            && ctx.oracle.timestamp_ms > 0
                            && ctx.oracle.timestamp_ms <= ctx.available_at_ms
                            && ctx.oracle.price > Decimal::ZERO
                            && ctx.oracle.mode != OracleMode::EquityMinuteClose
                            && ctx.forecast.as_ref().is_none_or(|f| {
                                f.observed_at_ms > 0 && f.observed_at_ms <= ctx.available_at_ms
                            })
                    }),
                "invalid archived venue context or publication order"
            );
            ensure!(
                leg.source_clock_ahead_bound_ms <= 1_000
                    && leg.lighter_clock.is_none_or(|policy| {
                        leg.lighter_market_id.is_some()
                            && leg.source_clock_ahead_bound_ms == 0
                            && policy.valid()
                    })
                    && (!(leg.use_hyperliquid_snapshots || leg.hyperliquid_book_mode.is_some())
                        || venue.hyperliquid_dex.is_some())
                    && (leg.book_mode.is_none()
                        || (venue.hyperliquid_dex.is_some() || external_context))
                    && usize::from(leg.use_hyperliquid_snapshots)
                        + usize::from(leg.hyperliquid_book_mode.is_some())
                        + usize::from(leg.book_mode.is_some())
                        <= 1,
                "invalid capture clock or snapshot policy"
            );
            ensure!(
                leg.available_notional >= Decimal::ZERO
                    && leg.available_notional <= Decimal::from(1_000_000_000)
                    && (!self.paper_entries || leg.available_notional > Decimal::ZERO),
                "invalid paper notional budget"
            );
            if let Some(rule) = leg.funding {
                ensure!(
                    rule.raw_rate_scale > Decimal::ZERO
                        && rule.raw_rate_scale <= Decimal::ONE
                        && (Decimal::ZERO..=Decimal::from(10_000)).contains(&rule.uncertainty_bps),
                    "invalid funding normalization"
                );
            }
            let payments = &self.settlements[i];
            let schedule = self.pair.legs[i].funding;
            ensure!(
                payments.windows(2).all(|w| w[0].at_ms < w[1].at_ms)
                    && payments.iter().all(|p| p.valid(schedule)),
                "invalid or duplicate normalized funding settlement"
            );
            let witnessed = &self.witnessed_settlements[i];
            if self.require_witness_availability || self.arrival_grid.is_some() {
                ensure!(
                    payments.is_empty() && witnessed.iter().all(|p| p.available_at_ms.is_some()),
                    "capture requires explicit publication availability for every funding settlement"
                );
            }
            ensure!(
                witnessed.windows(2).all(|w| w[0].at_ms < w[1].at_ms
                    && w[0].observable_at_ms() <= w[1].observable_at_ms())
                    && witnessed
                        .iter()
                        .all(|p| p.valid(schedule, self.funding_guard_ms)
                            && payments
                                .binary_search_by_key(&p.at_ms, |event| event.at_ms)
                                .is_err()),
                "invalid, duplicate or unguarded witnessed funding settlement"
            );
        }
        ensure!(
            self.equity_sessions
                .windows(2)
                .all(|w| w[0].observed_at_ms < w[1].observed_at_ms)
                && self.equity_sessions.iter().all(|s| s.observed_at_ms > 0
                    && s.opens_at_ms < s.closes_at_ms
                    && s.clear_until_ms > s.opens_at_ms),
            "invalid session observations"
        );
        match &self.reference {
            ReferenceFeed::Coinbase { product } => {
                ensure!(
                    self.pair.asset_class == AssetClass::Crypto && !product.is_empty(),
                    "Coinbase reference requires a crypto pair and product ID"
                );
            }
            ReferenceFeed::External { observations } => ensure!(
                observations
                    .windows(2)
                    .all(|w| w[0].available_at_ms < w[1].available_at_ms)
                    && observations.iter().all(|o| o.oracle.timestamp_ms > 0
                        && o.oracle.timestamp_ms <= o.available_at_ms
                        && o.oracle.price > Decimal::ZERO
                        && o.oracle.mode != OracleMode::EquityMinuteClose),
                "invalid external reference observations"
            ),
            ReferenceFeed::EquityMinuteBars {
                underlying_id,
                publication_delay_ms,
                bars,
            } => ensure!(
                self.pair.asset_class == AssetClass::Equity
                    && *underlying_id == self.pair.legs[0].underlying_id
                    && (1..=EQUITY_MINUTE_MS).contains(publication_delay_ms)
                    && self
                        .pair
                        .equity_minute_reference_max_age_ms
                        .is_some_and(|age| age >= *publication_delay_ms)
                    && !bars.is_empty()
                    && bars.windows(2).all(|w| w[0].ends_at_ms < w[1].ends_at_ms)
                    && bars.iter().all(|bar| bar.ends_at_ms >= EQUITY_MINUTE_MS
                        && bar.ends_at_ms.is_multiple_of(EQUITY_MINUTE_MS)
                        && bar.ends_at_ms.checked_add(*publication_delay_ms).is_some()
                        && bar.close > Decimal::ZERO),
                "invalid equity minute reference, underlying or publication policy"
            ),
            ReferenceFeed::ObservedEquityMinuteBars {
                underlying_id,
                bars,
            } => ensure!(
                self.pair.asset_class == AssetClass::Equity
                    && *underlying_id == self.pair.legs[0].underlying_id
                    && self.pair.equity_minute_reference_max_age_ms.is_some()
                    && !bars.is_empty()
                    && bars.windows(2).all(|w| {
                        w[0].ends_at_ms < w[1].ends_at_ms
                            && w[0].available_at_ms <= w[1].available_at_ms
                    })
                    && bars.iter().all(|bar| {
                        bar.ends_at_ms >= EQUITY_MINUTE_MS
                            && bar.ends_at_ms.is_multiple_of(EQUITY_MINUTE_MS)
                            && bar.ends_at_ms <= bar.available_at_ms
                            && bar.close > Decimal::ZERO
                    }),
                "invalid observed equity minute reference or availability order"
            ),
            ReferenceFeed::Missing => {}
        }
        if self.paper_entries && self.pair.asset_class == AssetClass::Equity {
            let has_reference = match &self.reference {
                ReferenceFeed::External { observations } => !observations.is_empty(),
                ReferenceFeed::EquityMinuteBars { .. }
                | ReferenceFeed::ObservedEquityMinuteBars { .. } => true,
                _ => false,
            };
            ensure!(
                has_reference && !self.equity_sessions.is_empty(),
                "equity paper entries require external reference and session data"
            );
        }
        Ok(())
    }
}

struct Compiler<'a> {
    config: &'a CaptureConfig,
    legs: [LegFeed<'a>; 2],
    coinbase: Option<Oracle>,
    last_frame_ms: Option<u64>,
    coverage: Coverage,
    book_availability: [TimingHistogram; 2],
    fresh_book_skew: TimingHistogram,
}

impl<'a> Compiler<'a> {
    fn new(config: &'a CaptureConfig) -> Self {
        Self {
            config,
            legs: std::array::from_fn(|i| LegFeed::new(&config.pair.legs[i], &config.legs[i])),
            coinbase: None,
            last_frame_ms: None,
            coverage: Coverage {
                paper_entries: config.paper_entries,
                ..Default::default()
            },
            book_availability: Default::default(),
            fresh_book_skew: Default::default(),
        }
    }

    fn apply(&mut self, row: Record<'_>) -> Result<()> {
        ensure!(
            matches!(
                row.source.as_str(),
                "lighter"
                    | "lighter_robinhood"
                    | "lighter_robinhood_trades"
                    | "hyperliquid"
                    | "hyperliquid_snapshot"
                    | "hyperliquid_trades"
                    | "hyperliquid_funding"
                    | "arcus"
                    | "arcus_funding"
                    | "arcus_snapshot"
                    | "arcus_trades"
                    | "bulk"
                    | "bulk_snapshot"
                    | "extended"
                    | "extended_index"
                    | "extended_trades"
                    | "lighter_trades"
                    | "coinbase"
                    | "binance"
            ),
            "unsupported capture source"
        );
        match (row.event.as_str(), row.payload) {
            ("connected", None)
                if matches!(
                    row.source.as_str(),
                    "hyperliquid" | "hyperliquid_trades" | "binance" | "arcus_trades"
                ) => {}
            ("subscribed", Some(_))
                if matches!(
                    row.source.as_str(),
                    "hyperliquid" | "hyperliquid_trades" | "arcus_trades"
                ) => {}
            ("disconnect" | "clock_refresh", None) => {
                if row.event == "clock_refresh" {
                    ensure!(
                        matches!(row.source.as_str(), "lighter" | "lighter_robinhood"),
                        "unexpected clock refresh source"
                    );
                    self.coverage.lighter_clock_refreshes += 1;
                } else {
                    *self
                        .coverage
                        .disconnects
                        .entry(row.source.clone())
                        .or_default() += 1;
                }
                for leg in &mut self.legs {
                    leg.disconnect(&row.source, row.market.as_deref());
                }
                if row.source == "coinbase" {
                    self.coinbase = None;
                }
            }
            ("clock_probe", Some(raw_payload)) => {
                ensure!(
                    matches!(row.source.as_str(), "lighter" | "lighter_robinhood"),
                    "unexpected clock probe source"
                );
                let payload: serde_json::Value = serde_json::from_str(raw_payload.get())?;
                self.coverage.lighter_clock_refreshes += 1;
                for leg in &mut self.legs {
                    leg.observe_clock_probe(
                        &row.source,
                        &payload,
                        row.request_sent_at_ms,
                        row.received_at_ms,
                    )?;
                }
            }
            ("message", Some(raw_payload)) => {
                if row.source == "extended_index" {
                    let payload: serde_json::Value = serde_json::from_str(raw_payload.get())?;
                    ensure!(
                        row.market.as_deref().is_some_and(|market| {
                            payload["data"]["m"].as_str() == Some(market)
                        }),
                        "Extended index market does not match capture envelope"
                    );
                }
                *self
                    .coverage
                    .source_messages
                    .entry(row.source.clone())
                    .or_default() += 1;
                if row.source == "coinbase" {
                    if let ReferenceFeed::Coinbase { product } = &self.config.reference {
                        let payload: serde_json::Value = serde_json::from_str(raw_payload.get())?;
                        if let Ok(Some(quote)) =
                            feeds::coinbase(&payload, product, row.received_at_ms)
                            && self
                                .coinbase
                                .is_none_or(|prior| quote.timestamp_ms >= prior.timestamp_ms)
                        {
                            self.coinbase = Some(quote);
                        }
                    }
                } else {
                    let raw_str = raw_payload.get();
                    let any_leg_matches = self.legs.iter().any(|leg| {
                        leg.accepts(&row.source) && leg.matches_payload_raw(&row.source, raw_str)
                    });
                    if !any_leg_matches {
                        return Ok(());
                    }
                    let payload: serde_json::Value = serde_json::from_str(raw_str)?;
                    for (i, leg) in self.legs.iter_mut().enumerate() {
                        if !leg.accepts(&row.source) {
                            continue;
                        }
                        match leg.apply(
                            &payload,
                            row.received_at_ms,
                            row.request_sent_at_ms,
                            &row.source,
                        ) {
                            Ok(feeds::Change::Book) => {
                                self.coverage.leg_book_updates[i] += 1;
                                self.coverage.leg_snapshot_updates[i] +=
                                    usize::from(row.source.ends_with("_snapshot"));
                                if let Some(book) = leg.book().filter(|book| book.tradable) {
                                    self.book_availability[i]
                                        .observe(row.available_at_ms - book.timestamp_ms);
                                }
                            }
                            Ok(feeds::Change::Gap) => match row.source.as_str() {
                                "extended" => self.coverage.extended_sequence_gaps[i] += 1,
                                "extended_index" => {
                                    self.coverage.extended_index_sequence_gaps[i] += 1
                                }
                                _ => self.coverage.lighter_nonce_gaps[i] += 1,
                            },
                            Ok(feeds::Change::Clock(ahead)) => {
                                self.coverage.clock_rejections[i] += 1;
                                self.coverage.max_rejected_clock_lead_ms[i] =
                                    self.coverage.max_rejected_clock_lead_ms[i].max(ahead);
                            }
                            Ok(feeds::Change::ClockUnavailable) => {
                                self.coverage.clock_unavailable[i] += 1;
                            }
                            Ok(feeds::Change::Other) => {}
                            Err(_) => {
                                self.coverage.rejected_publications[i] += 1;
                                if row.source == "extended_index" {
                                    leg.invalidate_extended_index();
                                } else {
                                    leg.disconnect(&row.source, row.market.as_deref());
                                }
                            }
                        }
                    }
                }
            }
            _ => anyhow::bail!("invalid capture record"),
        }
        Ok(())
    }

    fn emit(&mut self, now: u64, output: &mut impl Write, final_frame: bool) -> Result<()> {
        if self
            .last_frame_ms
            .is_some_and(|last| now <= last || (!final_frame && now - last < self.config.sample_ms))
        {
            return Ok(());
        }
        if self.config.arrival_grid.is_none() {
            ensure!(
                self.coverage.frames < MAX_FRAMES,
                "recording exceeds paper frame limit"
            );
        }
        let reference = match &self.config.reference {
            ReferenceFeed::Coinbase { .. } => self.coinbase,
            ReferenceFeed::External { observations } => observations
                .get(..observations.partition_point(|o| o.available_at_ms <= now))
                .and_then(|slice| slice.last())
                .map(|o| o.oracle),
            ReferenceFeed::EquityMinuteBars {
                publication_delay_ms,
                bars,
                ..
            } => {
                let visible_end = now.saturating_sub(*publication_delay_ms);
                bars.get(..bars.partition_point(|bar| bar.ends_at_ms <= visible_end))
                    .and_then(|slice| slice.last())
                    .map(|bar| Oracle {
                        price: bar.close,
                        timestamp_ms: bar.ends_at_ms,
                        mode: OracleMode::EquityMinuteClose,
                    })
            }
            ReferenceFeed::ObservedEquityMinuteBars { bars, .. } => bars
                .get(..bars.partition_point(|bar| bar.available_at_ms <= now))
                .and_then(|slice| slice.last())
                .map(|bar| Oracle {
                    price: bar.close,
                    timestamp_ms: bar.ends_at_ms,
                    mode: OracleMode::EquityMinuteClose,
                }),
            ReferenceFeed::Missing => None,
        }
        .unwrap_or(Oracle::MISSING_CAPTURE);
        let equity_session = self
            .config
            .equity_sessions
            .get(
                ..self
                    .config
                    .equity_sessions
                    .partition_point(|s| s.observed_at_ms <= now),
            )
            .and_then(|slice| slice.last())
            .copied();
        let legs = std::array::from_fn(|i| self.market_frame(i, now));
        let frame = Frame {
            now_ms: now,
            reference,
            equity_session,
            legs,
        };
        self.measure(&frame);
        line(output, &frame)?;
        self.last_frame_ms = Some(now);
        Ok(())
    }

    fn market_frame(&self, i: usize, now: u64) -> MarketFrame {
        let leg = &self.legs[i];
        let mut book = leg.book().cloned().unwrap_or_else(|| Book {
            market: self.config.pair.legs[i].market.clone(),
            timestamp_ms: 0,
            receipt_ms: None,
            tradable: false,
            bids: vec![],
            asks: vec![],
            bounds: None,
            available_notional: Decimal::ZERO,
        });
        if !self.config.preserve_book_receipts && self.config.arrival_grid.is_none() {
            book.receipt_ms = None;
        }
        if self.config.paper_entries {
            book.available_notional = self.config.legs[i].available_notional;
        }
        let payments = &self.config.settlements[i];
        let start = payments.partition_point(|p| p.at_ms <= self.last_frame_ms.unwrap_or(now));
        let end = payments.partition_point(|p| p.at_ms <= now);
        let witnessed = &self.config.witnessed_settlements[i];
        let witness_start = witnessed.partition_point(|p| match self.last_frame_ms {
            Some(prev) => p.observable_at_ms() <= prev,
            None => p.observable_at_ms() < now,
        });
        let witness_end = witnessed.partition_point(|p| p.observable_at_ms() <= now);
        let archived = &self.config.legs[i].archived_contexts;
        let visible = archived.partition_point(|ctx| ctx.available_at_ms <= now);
        let (oracle, forecast) = if let Some(ctx) = archived[..visible].last() {
            (ctx.oracle, ctx.forecast.clone())
        } else {
            (
                leg.context()
                    .map_or(Oracle::MISSING_CAPTURE, |ctx| ctx.oracle),
                leg.context().and_then(|ctx| self.forecast(i, now, ctx)),
            )
        };
        MarketFrame {
            book,
            oracle,
            forecast,
            settled: payments[start..end].to_vec(),
            witnessed_settlements: witnessed[witness_start..witness_end].to_vec(),
        }
    }

    fn forecast(&self, i: usize, now: u64, ctx: ContextTick) -> Option<FundingForecast> {
        let rule = self.config.legs[i].funding?;
        let schedule = self.config.pair.legs[i].funding;
        let observed = ctx.oracle.timestamp_ms;
        let origin = if self.config.legs[i].lighter_market_id.is_some() {
            let settled = ctx.last_settled_ms?;
            let raw_published = ctx.raw_published_ms?;
            if settled > raw_published || settled > now {
                return None;
            }
            let delay = ((settled % schedule.interval_ms) + schedule.interval_ms
                - schedule.offset_ms)
                % schedule.interval_ms;
            if delay > self.config.funding_guard_ms.max(1_000) {
                return None;
            }
            settled
        } else {
            observed
        };
        let remainder = origin % schedule.interval_ms;
        let delay = if remainder < schedule.offset_ms {
            schedule.offset_ms - remainder
        } else {
            schedule.interval_ms - (remainder - schedule.offset_ms)
        };
        let at_ms = origin.checked_add(delay)?;
        let rate = ctx.raw_rate?.checked_mul(rule.raw_rate_scale)?;
        if at_ms <= now
            || observed > now
            || rate.abs() > Decimal::ONE
            || ctx.oracle.mode != OracleMode::LiveExternal
        {
            return None;
        }
        // Only the next payment can be inferred from an observed context.
        Some(FundingForecast {
            observed_at_ms: observed,
            payments: vec![FundingPoint {
                at_ms,
                rate,
                uncertainty_bps: rule.uncertainty_bps,
                oracle_price: ctx.funding_price?,
            }],
        })
    }

    fn measure(&mut self, frame: &Frame) {
        let now = frame.now_ms;
        let pair = &self.config.pair;
        let fresh_books = frame.legs.each_ref().map(|leg| {
            leg.book.tradable && fresh(leg.book.timestamp_ms, now, pair.planner.max_quote_age_ms)
        });
        let both_books = fresh_books[0] && fresh_books[1];
        let synchronized = if both_books {
            let skew = frame.legs[0]
                .book
                .timestamp_ms
                .abs_diff(frame.legs[1].book.timestamp_ms);
            self.fresh_book_skew.observe(skew);
            skew <= pair.planner.max_quote_skew_ms
        } else {
            false
        };
        let is_reference = |oracle: Oracle| {
            oracle.mode == OracleMode::LiveExternal
                && fresh(oracle.timestamp_ms, now, pair.oracle_max_age_ms)
        };
        let reference = pair.usable_reference(frame.reference, frame.equity_session, now);
        let oracles = frame.legs.iter().all(|leg| is_reference(leg.oracle));
        let session = frame.equity_session.is_some_and(|s| {
            !s.halted && now >= s.opens_at_ms && now < s.closes_at_ms.min(s.clear_until_ms)
        });
        let counts = &mut self.coverage;
        counts.first_frame_ms.get_or_insert(now);
        counts.last_frame_ms = Some(now);
        counts.frames += 1;
        counts.fresh_book_pair_frames += usize::from(both_books);
        counts.synchronized_book_pair_frames += usize::from(synchronized);
        counts.fresh_reference_frames += usize::from(reference);
        counts.fresh_venue_oracle_frames += usize::from(oracles);
        counts.equity_session_frames += usize::from(session);
        counts.joined_input_frames += usize::from(
            synchronized
                && reference
                && oracles
                && (pair.asset_class == AssetClass::Crypto || session),
        );
        for (i, leg) in frame.legs.iter().enumerate() {
            counts.leg_fresh_book_frames[i] += usize::from(fresh_books[i]);
            counts.settlement_records_written[i] += leg.settled.len();
            counts.witnessed_settlement_records_written[i] += leg.witnessed_settlements.len();
        }
    }
}

pub fn compile(
    config: &CaptureConfig,
    input: impl BufRead,
    output: impl Write,
    registry: &VenueRegistry,
) -> Result<Coverage> {
    compile_with_options(config, config.precise_times, input, output, registry)
}

pub fn compile_with_options(
    config: &CaptureConfig,
    precise_times: bool,
    mut input: impl BufRead,
    mut output: impl Write,
    registry: &VenueRegistry,
) -> Result<Coverage> {
    config.validate(registry)?;
    let grid = config.arrival_grid;
    ensure!(
        grid.is_none() || precise_times,
        "10 ms arrival grid requires precise capture times"
    );
    let mut compiler = Compiler::new(config);
    let mut precise_clock = precise_times.then(PreciseClockAudit::default);
    line(
        &mut output,
        &Header {
            independent_books: config.independent_books.then_some(true),
            pair: &config.pair,
            one_way_latency_ms: config.one_way_latency_ms,
            trade_from_ms: config.trade_from_ms,
            funding_guard_ms: config.funding_guard_ms,
        },
    )?;
    let mut bytes = Vec::new();
    let mut group = 0;
    let mut last_available_ms = 0;
    let mut ended = false;
    while read_line_bytes(&mut input, &mut bytes)
        .with_context(|| format!("capture line {}", compiler.coverage.records + 1))?
    {
        let mut row: Record<'_> = serde_json::from_slice(&bytes)
            .with_context(|| format!("capture line {}", compiler.coverage.records + 1))?;
        ensure!(!ended, "data after capture footer");
        if let Some(audit) = &mut precise_clock {
            let stamp = row
                .capture_timing
                .map(|raw| serde_json::from_str::<CaptureTiming>(raw.get()))
                .transpose()
                .with_context(|| {
                    format!("capture timing line {}", compiler.coverage.records + 1)
                })?;
            let timing_source = if row.event == "clock_probe" {
                match row.source.as_str() {
                    "lighter" => "lighter_clock_probe",
                    "lighter_robinhood" => "lighter_robinhood_clock_probe",
                    other => other,
                }
            } else {
                row.source.as_str()
            };
            row.available_at_ms = audit
                .observe(
                    stamp,
                    timing_source,
                    &row.event,
                    row.market.as_deref(),
                    row.received_at_ms,
                    row.available_at_ms,
                )
                .with_context(|| {
                    format!("capture timing line {}", compiler.coverage.records + 1)
                })?;
        }
        let now = row.available_at_ms;
        row.validate_arrival(last_available_ms, group)
            .with_context(|| format!("capture record {}", compiler.coverage.records + 1))
            .context("invalid capture arrival order")?;
        if let Some(grid) = grid.filter(|_| compiler.coverage.records == 0) {
            ensure!(now <= grid.start_ms, "capture starts after arrival grid");
        }
        last_available_ms = now;
        compiler.coverage.records += 1;
        if row.source == "collector"
            && matches!(row.event.as_str(), "segment_start" | "segment_end")
        {
            ensure!(
                row.payload.is_some(),
                "collector segment boundary missing payload"
            );
            continue;
        }
        if row.source == "collector" && row.event == "end" && row.payload.is_none() {
            if let Some(grid) = grid {
                ensure!(now >= grid.end_ms, "capture ends before arrival grid");
                grid.emit_through(now, &mut compiler, &mut output)?;
            } else {
                compiler.emit(group, &mut output, true)?;
            }
            ended = true;
            continue;
        }
        if now > group {
            if let Some(grid) = grid {
                grid.emit_through(now - 1, &mut compiler, &mut output)?;
            } else if group > 0 {
                compiler.emit(group, &mut output, false)?;
            }
        }
        group = now;
        compiler.apply(row)?;
    }
    ensure!(
        ended && compiler.coverage.frames > 0,
        "capture incomplete or empty"
    );
    output.flush()?;
    compiler.coverage.book_age_at_availability_ms =
        compiler.book_availability.map(TimingHistogram::summarize);
    compiler.coverage.fresh_book_skew_ms = compiler.fresh_book_skew.summarize();
    compiler.coverage.lighter_clock = compiler.legs.each_ref().map(LegFeed::clock_audit);
    compiler.coverage.arrival_grid_ms = grid.map(|_| arrival_grid::ARRIVAL_TICK_MS);
    if let Some(audit) = precise_clock {
        compiler.coverage.availability_rule = Some("ceil_available_wall_ns_to_ms");
        compiler.coverage.capture_run_id = audit.run_id().map(str::to_owned);
        compiler.coverage.precise_records = Some(audit.records());
    }
    Ok(compiler.coverage)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod clock_probe_tests {
    use super::*;
    use serde_json::{Value, json};

    const T: u64 = 1_800_000_000_000;

    fn probe_config() -> CaptureConfig {
        let mut config: CaptureConfig =
            serde_json::from_str(include_str!("../examples/eth_capture.json")).unwrap();
        config.sample_ms = 100;
        config.legs[0].lighter_clock = Some(LighterClockPolicy {
            max_rtt_ms: 50,
            valid_for_ms: 250,
            drift_margin_ms: 2,
        });
        config
    }

    fn lighter_msg(
        source: &str,
        at: u64,
        source_at: u64,
        published_at: u64,
        (nonce, previous): (u64, u64),
        request_sent: Option<u64>,
    ) -> Value {
        let snapshot = previous == 0;
        let mut row = json!({
            "source": source,
            "event": "message",
            "received_at_ms": at,
            "available_at_ms": at,
            "payload": {
                "type": if snapshot { "subscribed/order_book" } else { "update/order_book" },
                "channel": "order_book:0",
                "timestamp": published_at,
                "order_book": {
                    "nonce": nonce,
                    "begin_nonce": previous,
                    "last_updated_at": source_at * 1000,
                    "bids": [{"price": "1999.9", "size": "4"}],
                    "asks": [{"price": "2000.1", "size": "5"}]
                }
            }
        });
        if let Some(sent) = request_sent {
            row["request_sent_at_ms"] = json!(sent);
        }
        row
    }

    fn clock_probe_row(source: &str, sent: u64, received: u64, published: u64) -> Value {
        json!({
            "source": source,
            "event": "clock_probe",
            "received_at_ms": received,
            "available_at_ms": received,
            "request_sent_at_ms": sent,
            "payload": {
                "type": "subscribed/market_stats",
                "channel": "market_stats:0",
                "timestamp": published,
                "market_stats": {
                    "market_id": 0,
                    "symbol": "ETH",
                    "index_price": "2000.0"
                }
            }
        })
    }

    fn footer_row(at: u64) -> Value {
        json!({"source":"collector","event":"end","received_at_ms":at,"available_at_ms":at})
    }

    fn replay_rows(config: &CaptureConfig, rows: &[Value]) -> (Coverage, Vec<Value>) {
        let text: String = rows.iter().map(|row| format!("{row}\n")).collect();
        let mut out = Vec::new();
        let coverage =
            compile(config, text.as_bytes(), &mut out, &VenueRegistry::default()).unwrap();
        let frames = String::from_utf8(out)
            .unwrap()
            .lines()
            .skip(1)
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        (coverage, frames)
    }

    #[test]
    fn clock_probe_renews_lighter_clock_without_gap() {
        let cfg = probe_config();
        let rows = [
            lighter_msg("lighter", T, T + 10, T + 20, (10, 0), Some(T - 20)),
            lighter_msg("lighter", T + 100, T + 110, T + 120, (11, 10), None),
            clock_probe_row("lighter", T + 180, T + 200, T + 220),
            lighter_msg("lighter", T + 300, T + 310, T + 320, (12, 11), None),
            lighter_msg("lighter", T + 400, T + 410, T + 420, (13, 12), None),
            footer_row(T + 500),
        ];
        let (coverage, frames) = replay_rows(&cfg, &rows);
        assert_eq!(coverage.lighter_clock_refreshes, 1);
        assert_eq!(coverage.clock_unavailable, [0, 0]);
        assert_eq!(coverage.lighter_nonce_gaps, [0, 0]);
        assert!(coverage.disconnects.is_empty());
        assert_eq!(frames.len(), 5);
        for frame in &frames {
            assert!(
                frame["legs"][0]["book"]["timestamp_ms"].as_u64().unwrap() > 0,
                "expected continuous calibrated book timestamp across clock probe renewal: {frame}"
            );
            assert_eq!(frame["legs"][0]["book"]["tradable"], true);
        }
        let audit = coverage.lighter_clock[0].unwrap();
        assert_eq!(audit.probes, 2);
        assert_eq!(audit.first_received_at_ms, Some(T + 200));
        assert!(!audit.conflicting);
    }

    #[test]
    fn conflicting_clock_probe_fails_closed_and_clears_book() {
        let cfg = probe_config();
        let rows = [
            lighter_msg("lighter", T, T + 10, T + 20, (10, 0), Some(T - 20)),
            clock_probe_row("lighter", T + 80, T + 100, T + 160),
            lighter_msg("lighter", T + 200, T + 210, T + 220, (11, 10), None),
            footer_row(T + 300),
        ];
        let (coverage, frames) = replay_rows(&cfg, &rows);
        assert_eq!(coverage.lighter_clock_refreshes, 1);
        assert_eq!(coverage.clock_unavailable, [1, 0]);
        assert!(
            frames[0]["legs"][0]["book"]["timestamp_ms"]
                .as_u64()
                .unwrap()
                > 0
        );
        assert_eq!(frames[1]["legs"][0]["book"]["timestamp_ms"], 0);
        assert_eq!(frames[1]["legs"][0]["book"]["tradable"], false);
        assert_eq!(frames[2]["legs"][0]["book"]["timestamp_ms"], 0);
        assert_eq!(frames[2]["legs"][0]["book"]["tradable"], false);
        let audit = coverage.lighter_clock[0].unwrap();
        assert!(audit.conflicting);
        assert!(audit.interval.is_none());
    }

    #[test]
    fn clock_probe_preserves_domain_isolation_and_precise_epochs() {
        let mut cfg = probe_config();
        cfg.pair.legs[0].venue = "lighter_robinhood".into();
        let run_id = "0123456789abcdef0123456789abcdef";
        let stamp = |seq: u64, epoch: u64, dt_ms: u64| {
            let at = T + dt_ms;
            json!({
                "run_id": run_id,
                "sequence": seq,
                "connection_epoch": epoch,
                "receipt_wall_ns": at * 1_000_000 + 100_000,
                "receipt_monotonic_ns": dt_ms * 1_000_000 + 10_100_000,
                "available_wall_ns": at * 1_000_000 + 200_000,
                "available_monotonic_ns": dt_ms * 1_000_000 + 10_200_000,
            })
        };

        let mut init = lighter_msg(
            "lighter_robinhood",
            T,
            T + 10,
            T + 20,
            (10, 0),
            Some(T - 20),
        );
        init["capture_timing"] = stamp(1, 1, 0);

        let mut core_probe = clock_probe_row("lighter", T + 30, T + 50, T + 150);
        core_probe["capture_timing"] = stamp(2, 1, 50);

        let mut rh_probe1 = clock_probe_row("lighter_robinhood", T + 80, T + 100, T + 120);
        rh_probe1["capture_timing"] = stamp(3, 1, 100);

        let mut rh_probe2 = clock_probe_row("lighter_robinhood", T + 180, T + 200, T + 220);
        rh_probe2["capture_timing"] = stamp(4, 2, 200);

        let mut update = lighter_msg(
            "lighter_robinhood",
            T + 300,
            T + 310,
            T + 320,
            (11, 10),
            None,
        );
        update["capture_timing"] = stamp(5, 1, 300);

        let mut end = footer_row(T + 400);
        end["capture_timing"] = stamp(6, 0, 400);

        let text: String = [init, core_probe, rh_probe1, rh_probe2, update, end]
            .iter()
            .map(|row| format!("{row}\n"))
            .collect();
        let mut out = Vec::new();
        let coverage = compile_with_options(
            &cfg,
            true,
            text.as_bytes(),
            &mut out,
            &VenueRegistry::default(),
        )
        .unwrap();
        assert_eq!(coverage.precise_records, Some(6));
        assert_eq!(coverage.lighter_clock_refreshes, 3);
        assert_eq!(coverage.clock_unavailable, [0, 0]);
        let audit = coverage.lighter_clock[0].unwrap();
        assert!(!audit.conflicting);
        assert_eq!(audit.probes, 3);

        // Non-Lighter clock_probe source must fail closed.
        let mut bad_probe = clock_probe_row("hyperliquid", T + 80, T + 100, T + 120);
        bad_probe
            .as_object_mut()
            .unwrap()
            .remove("request_sent_at_ms");
        let bad_text: String = [
            lighter_msg(
                "lighter_robinhood",
                T,
                T + 10,
                T + 20,
                (10, 0),
                Some(T - 20),
            ),
            bad_probe,
            footer_row(T + 200),
        ]
        .iter()
        .map(|row| format!("{row}\n"))
        .collect();
        let mut bad_out = Vec::new();
        assert!(
            compile(
                &cfg,
                bad_text.as_bytes(),
                &mut bad_out,
                &VenueRegistry::default()
            )
            .is_err()
        );
    }
}
