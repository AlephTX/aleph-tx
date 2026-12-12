use super::{LegConfig, LighterClockAudit};
use crate::strategy::relative_value::{Book, Level, MarketTerms, Oracle, OracleMode};
use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::Value;
use std::{borrow::Cow, collections::BTreeMap};

const LEVELS: usize = 20;
const MAX_LIGHTER_LEVELS: usize = 50_000;

pub(super) enum Change {
    Book,
    Gap,
    Clock(u64),
    ClockUnavailable,
    Other,
}

#[derive(Clone, Copy)]
pub(super) struct ContextTick {
    pub oracle: Oracle,
    pub raw_rate: Option<Decimal>,
    pub funding_price: Option<Decimal>,
    pub last_settled_ms: Option<u64>,
    pub raw_published_ms: Option<u64>,
}

pub(super) struct LegFeed<'a> {
    venue: String,
    market: String,
    config: &'a LegConfig,
    depth: LighterDepth,
    book: Option<Book>,
    book_from_snapshot: bool,
    latest_full_book_ms: u64,
    context: Option<ContextTick>,
    extended_index_sequence: u64,
    lighter_clock: LighterClockAudit,
}

impl<'a> LegFeed<'a> {
    pub fn new(terms: &MarketTerms, config: &'a LegConfig) -> Self {
        Self {
            venue: terms.venue.clone(),
            market: terms.market.clone(),
            config,
            depth: LighterDepth::default(),
            book: None,
            book_from_snapshot: false,
            latest_full_book_ms: 0,
            context: None,
            extended_index_sequence: 0,
            lighter_clock: LighterClockAudit::default(),
        }
    }

    pub fn accepts(&self, source: &str) -> bool {
        match self.venue.as_str() {
            "lighter" | "lighter_robinhood" => source == self.venue,
            "extended" => {
                source == "extended" || (source == "extended_index" && self.config.external_oracle)
            }
            "arcus" | "bulk" => {
                let rest_venue = source.strip_suffix("_snapshot");
                rest_venue.unwrap_or(source) == self.venue
                    && self
                        .config
                        .book_mode(&self.venue)
                        .includes(rest_venue.is_some())
            }
            _ => {
                source == "hyperliquid"
                    || (source == "hyperliquid_snapshot"
                        && self.config.book_mode(&self.venue).includes(true))
            }
        }
    }

    pub fn disconnect(&mut self, source: &str, market: Option<&str>) {
        if !self.accepts(source) || market.is_some_and(|value| value != self.market) {
            return;
        }
        match source {
            "lighter" | "lighter_robinhood" => {
                self.depth = LighterDepth::default();
                self.book = None;
                self.context = None;
                self.lighter_clock = LighterClockAudit::default();
            }
            "hyperliquid_snapshot" | "arcus_snapshot" | "bulk_snapshot" => {
                self.invalidate_full_book(true)
            }
            "arcus" | "bulk" => self.invalidate_full_book(false),
            "extended" => {
                self.depth = LighterDepth::default();
                self.book = None;
            }
            "extended_index" => {
                self.context = None;
                self.extended_index_sequence = 0;
            }
            _ => {
                self.context = None;
                self.invalidate_full_book(false);
            }
        }
    }

    fn invalidate_full_book(&mut self, snapshot: bool) {
        if self.book_from_snapshot == snapshot {
            self.book = None;
        }
    }

    pub fn book(&self) -> Option<&Book> {
        self.book.as_ref()
    }

    pub fn context(&self) -> Option<ContextTick> {
        self.context
    }

    pub fn invalidate_extended_index(&mut self) {
        self.context = None;
        self.extended_index_sequence = u64::MAX;
    }

    pub fn clock_audit(&self) -> Option<LighterClockAudit> {
        self.config.lighter_clock.map(|_| self.lighter_clock)
    }

    pub fn observe_clock_probe(
        &mut self,
        source: &str,
        payload: &Value,
        request_sent: Option<u64>,
        received: u64,
    ) -> Result<()> {
        if !self.accepts(source) {
            return Ok(());
        }
        if let (Some(policy), Some(sent)) = (self.config.lighter_clock, request_sent) {
            let kind = payload["type"].as_str().unwrap_or_default();
            ensure!(
                matches!(kind, "subscribed/market_stats" | "subscribed/order_book"),
                "unexpected Lighter clock probe type"
            );
            let published = payload["timestamp"]
                .as_u64()
                .context("missing Lighter clock probe timestamp")?;
            if self.lighter_clock.conflicting {
                self.book = None;
                self.context = None;
                return Ok(());
            }
            let mut single = LighterClockAudit::default();
            single.observe(policy, sent, received, published);
            if single.probes == 0 {
                return Ok(());
            }
            let expired = self
                .lighter_clock
                .first_received_at_ms
                .is_some_and(|first| received.abs_diff(first) > policy.valid_for_ms);
            if expired {
                // Prior calibration expired; start a fresh epoch without clearing
                // depth state while preserving accumulated probe count.
                self.lighter_clock.first_received_at_ms = None;
                self.lighter_clock.interval = None;
            }
            let prev_probes = self.lighter_clock.probes;
            self.lighter_clock
                .observe(policy, sent, received, published);
            if self.lighter_clock.conflicting {
                self.book = None;
                self.context = None;
            } else if self.lighter_clock.probes > prev_probes {
                // Renew calibration lifetime and advance the active interval so
                // continuous multi-hour captures track gradual clock drift without
                // tripping cumulative intersection conflicts.
                self.lighter_clock.first_received_at_ms = Some(received);
                self.lighter_clock.interval = single.interval;
            }
        }
        Ok(())
    }

    /// Fast zero-DOM market pre-filter over a validated `RawValue` JSON slice.
    /// Returns `false` only when the payload positively identifies an unrelated market;
    /// any matching or structurally ambiguous payload returns `true` so `apply()` runs
    /// full validation and error reporting unchanged.
    pub fn matches_payload_raw(&self, source: &str, raw_payload: &str) -> bool {
        #[derive(Deserialize)]
        struct ChannelPeek<'a> {
            #[serde(borrow)]
            channel: Option<Cow<'a, str>>,
        }
        #[derive(Deserialize)]
        struct HlCoinPeek<'a> {
            #[serde(borrow)]
            coin: Option<Cow<'a, str>>,
        }
        #[derive(Deserialize)]
        struct HlPeek<'a> {
            #[serde(borrow)]
            data: Option<HlCoinPeek<'a>>,
        }
        #[derive(Deserialize)]
        struct ArcusPeek<'a> {
            #[serde(borrow)]
            channel: Option<Cow<'a, str>>,
            #[serde(borrow)]
            id: Option<Cow<'a, str>>,
        }

        match source {
            "lighter" | "lighter_robinhood" => {
                let Some(market_id) = self.config.lighter_market_id else {
                    return true;
                };
                match serde_json::from_str::<ChannelPeek<'_>>(raw_payload) {
                    Ok(peek) => {
                        let ch = peek.channel.as_deref().unwrap_or_default();
                        ch.split_once(':')
                            .or_else(|| ch.split_once('/'))
                            .and_then(|(_, id)| id.parse::<u16>().ok())
                            == Some(market_id)
                    }
                    Err(_) => true,
                }
            }
            "hyperliquid" | "hyperliquid_snapshot" => {
                match serde_json::from_str::<HlPeek<'_>>(raw_payload) {
                    Ok(peek) => {
                        peek.data.and_then(|d| d.coin).as_deref() == Some(self.market.as_str())
                    }
                    Err(_) => true,
                }
            }
            "arcus" => match serde_json::from_str::<ArcusPeek<'_>>(raw_payload) {
                Ok(peek) => {
                    peek.channel.as_deref() == Some("l2Orderbook")
                        && peek.id.as_deref() == Some(self.market.as_str())
                }
                Err(_) => true,
            },
            _ => true,
        }
    }

    pub fn apply(
        &mut self,
        payload: &Value,
        received: u64,
        request_sent: Option<u64>,
        source: &str,
    ) -> Result<Change> {
        match source {
            "lighter" | "lighter_robinhood" => {
                let id = self
                    .config
                    .lighter_market_id
                    .context("missing Lighter ID")?;
                self.apply_lighter(payload, received, request_sent, id)
            }
            "arcus" | "arcus_snapshot" | "bulk" | "bulk_snapshot" => {
                self.apply_external_book(payload, received, source)
            }
            "extended" => self.apply_extended(payload, received),
            "extended_index" => self.apply_extended_index(payload, received),
            _ => self.apply_hyperliquid(payload, received, source == "hyperliquid_snapshot"),
        }
    }

    fn apply_extended_index(&mut self, payload: &Value, received: u64) -> Result<Change> {
        let data = &payload["data"];
        if data["m"].as_str() != Some(self.market.as_str()) {
            return Ok(Change::Other);
        }
        let sequence = payload["seq"]
            .as_u64()
            .context("missing Extended index sequence")?;
        let calculated = data["ts"].as_u64().context("missing Extended index time")?;
        let published = payload["ts"]
            .as_u64()
            .context("missing Extended publication time")?;
        ensure!(
            payload["type"] == "IP" && calculated <= published,
            "invalid Extended index publication"
        );
        let prior = self.extended_index_sequence;
        if sequence == 0 || (prior != 0 && prior.checked_add(1) != Some(sequence)) {
            // Block all publications until a disconnect resets the sequence.
            self.invalidate_extended_index();
            return Ok(Change::Gap);
        }
        self.extended_index_sequence = sequence;
        let Some(timestamp) = self
            .source_time(calculated, received)
            .filter(|_| self.source_time(published, received).is_some())
        else {
            self.context = None;
            return Ok(Change::Clock(published.saturating_sub(received)));
        };
        if self
            .context
            .is_some_and(|previous| timestamp < previous.oracle.timestamp_ms)
        {
            self.invalidate_extended_index();
            return Ok(Change::Clock(0));
        }
        let price =
            Decimal::from_str_exact(data["p"].as_str().context("missing Extended index price")?)?;
        self.set_context(timestamp, price, None, None, None)?;
        Ok(Change::Other)
    }

    fn apply_extended(&mut self, payload: &Value, received: u64) -> Result<Change> {
        let data = &payload["data"];
        if data["m"].as_str() != Some(self.market.as_str()) {
            return Ok(Change::Other);
        }
        let sequence = payload["seq"]
            .as_u64()
            .filter(|v| *v > 0)
            .context("invalid Extended sequence")?;
        let snapshot = match payload["type"].as_str() {
            Some("SNAPSHOT") => true,
            Some("DELTA") => false,
            _ => anyhow::bail!("invalid Extended book type"),
        };
        let raw = payload["ts"]
            .as_u64()
            .context("missing Extended book time")?;
        let Some(time) = self.source_time(raw, received) else {
            self.book = None;
            self.depth = LighterDepth::default();
            return Ok(Change::Clock(raw.saturating_sub(received)));
        };
        let levels = |side: &Value| -> Result<Vec<LighterLevel>> {
            #[derive(Deserialize)]
            struct ExtendedLevel {
                p: String,
                q: Option<String>,
                c: Option<String>,
            }
            Vec::<ExtendedLevel>::deserialize(side)?
                .into_iter()
                .map(|level| {
                    // Full snapshots can omit c. A delta's q is a signed change.
                    let size = if snapshot { level.q } else { level.c }
                        .context("missing Extended absolute quantity")?;
                    Ok(LighterLevel {
                        price: level.p,
                        size,
                    })
                })
                .collect()
        };
        let prior = self.depth.nonce;
        if prior.is_some_and(|p| p.checked_add(1) != Some(sequence)) {
            self.book = None;
            self.depth = LighterDepth::default();
            return Ok(Change::Gap);
        }
        if prior.is_some_and(|_| time < self.depth.time) {
            self.book = None;
            self.depth = LighterDepth::default();
            return Ok(Change::Clock(0));
        }
        let update = LighterUpdate {
            nonce: sequence,
            begin_nonce: sequence - 1,
            last_updated_at: 0,
            bids: levels(&data["b"])?,
            asks: levels(&data["a"])?,
        };
        let change = self.depth.apply(time, update, snapshot)?;
        match change {
            Change::Book => {
                let [bids, asks] = self.depth.levels();
                self.set_book(time, received, bids, asks);
            }
            Change::Gap => self.book = None,
            _ => {}
        }
        Ok(change)
    }

    fn apply_lighter(
        &mut self,
        payload: &Value,
        received: u64,
        request_sent: Option<u64>,
        market_id: u16,
    ) -> Result<Change> {
        let channel = payload["channel"].as_str().unwrap_or_default();
        if channel
            .split_once(':')
            .or_else(|| channel.split_once('/'))
            .and_then(|(_, id)| id.parse::<u16>().ok())
            != Some(market_id)
        {
            return Ok(Change::Other);
        }
        let kind = payload["type"].as_str().unwrap_or_default();
        if let (Some(policy), Some(sent)) = (self.config.lighter_clock, request_sent)
            && matches!(kind, "subscribed/order_book" | "subscribed/market_stats")
        {
            let published = payload["timestamp"]
                .as_u64()
                .context("missing Lighter subscription time")?;
            self.lighter_clock
                .observe(policy, sent, received, published);
            if self.lighter_clock.conflicting {
                self.book = None;
                self.context = None;
            }
        }
        match kind {
            "subscribed/order_book" | "update/order_book" => {
                let snapshot = payload["type"] == "subscribed/order_book";
                let update = LighterUpdate::deserialize(&payload["order_book"])?;
                let raw_time = update.last_updated_at / 1_000;
                ensure!(raw_time > 0, "missing Lighter book source time");
                let checked_time = if self.config.lighter_clock.is_some() {
                    payload["timestamp"]
                        .as_u64()
                        .filter(|published| raw_time <= *published)
                        .context("Lighter book commit exceeds or lacks publication time")?
                } else {
                    raw_time
                };
                let change = self.depth.apply(update.last_updated_at, update, snapshot)?;
                match change {
                    Change::Book => {
                        let time = match self.lighter_time(raw_time, checked_time, received) {
                            Ok(time) => time,
                            Err(change) => {
                                self.book = None;
                                return Ok(change);
                            }
                        };
                        let [bids, asks] = self.depth.levels();
                        self.set_book(time, received, bids, asks);
                    }
                    Change::Gap => self.book = None,
                    _ => {}
                }
                Ok(change)
            }
            "subscribed/market_stats" | "update/market_stats" => {
                #[derive(Deserialize)]
                struct Stats {
                    market_id: u16,
                    symbol: String,
                    index_price: String,
                    mark_price: Option<String>,
                    current_funding_rate: Option<String>,
                    funding_timestamp: Option<u64>,
                }
                let value = Stats::deserialize(&payload["market_stats"])?;
                ensure!(
                    value.market_id == market_id && value.symbol == self.market,
                    "Lighter market ID does not match configured symbol"
                );
                let raw_time = payload["timestamp"]
                    .as_u64()
                    .context("missing Lighter context time")?;
                let time = match self.lighter_time(raw_time, raw_time, received) {
                    Ok(time) => time,
                    Err(change) => {
                        self.context = None;
                        return Ok(change);
                    }
                };
                let parse_dec = |s: &Option<String>| s.as_deref().map(str::parse).transpose();
                let (rate, mark) = (
                    parse_dec(&value.current_funding_rate)?,
                    parse_dec(&value.mark_price)?,
                );
                let settled = value
                    .funding_timestamp
                    .filter(|t| *t > 0 && *t <= raw_time)
                    .map(|s| (s, raw_time));
                self.set_context(time, value.index_price.parse()?, rate, mark, settled)?;
                Ok(Change::Other)
            }
            _ => Ok(Change::Other),
        }
    }

    fn apply_hyperliquid(
        &mut self,
        payload: &Value,
        received: u64,
        snapshot: bool,
    ) -> Result<Change> {
        let data = &payload["data"];
        if data["coin"].as_str() != Some(self.market.as_str()) {
            return Ok(Change::Other);
        }
        let use_book = self.config.book_mode(&self.venue).includes(snapshot);
        match payload["channel"].as_str().unwrap_or_default() {
            "l2Book" if use_book => {
                let book = crate::exchanges::hyperliquid::L2Book::deserialize(data)?;
                let Some(time) = self.source_time(book.time, received) else {
                    self.invalidate_full_book(snapshot);
                    return Ok(Change::Clock(book.time.saturating_sub(received)));
                };
                // Both transports use the exchange clock. Retain the last
                // accepted publication time across transport failures.
                if time <= self.latest_full_book_ms {
                    return Ok(Change::Other);
                }
                let [bids, asks] = book.levels.map(|levels| {
                    levels
                        .into_iter()
                        .take(LEVELS)
                        .map(|l| parse_level(&l.px, &l.sz, false))
                        .collect::<Result<Vec<_>>>()
                });
                self.set_book(time, received, bids?, asks?);
                self.latest_full_book_ms = time;
                self.book_from_snapshot = snapshot;
                Ok(Change::Book)
            }
            "activeAssetCtx" if !snapshot => {
                let ctx = &data["ctx"];
                let price = ctx["oraclePx"]
                    .as_str()
                    .context("missing Hyperliquid oracle price")?
                    .parse()?;
                let raw_rate = ctx["funding"].as_str().map(str::parse).transpose()?;
                // The native active context carries no exchange publication time.
                let time = if self.config.accept_receipt_time_for_oracle {
                    received
                } else {
                    0
                };
                self.set_context(time, price, raw_rate, Some(price), None)?;
                Ok(Change::Other)
            }
            _ => Ok(Change::Other),
        }
    }

    fn apply_external_book(
        &mut self,
        payload: &Value,
        received: u64,
        source: &str,
    ) -> Result<Change> {
        let snapshot = source.ends_with("_snapshot");
        let data = match source {
            "arcus"
                if payload["channel"] == "l2Orderbook"
                    && matches!(
                        payload["type"].as_str(),
                        Some("subscribed" | "channel_data")
                    )
                    && payload["id"].as_str() == Some(self.market.as_str()) =>
            {
                &payload["contents"]
            }
            "bulk"
                if payload["type"] == "l2Snapshot"
                    && payload["data"]["book"]["symbol"].as_str() == Some(self.market.as_str()) =>
            {
                &payload["data"]["book"]
            }
            _ if snapshot => {
                let requested = payload["market"]
                    .as_str()
                    .context("missing requested market")?;
                if requested != self.market {
                    return Ok(Change::Other);
                }
                &payload["data"]
            }
            _ => return Ok(Change::Other),
        };
        let (raw_ms, bids, asks) = if self.venue == "arcus" {
            #[derive(Deserialize)]
            struct ArcusSnapshot {
                timestamp: u64,
                bids: Vec<[String; 2]>,
                asks: Vec<[String; 2]>,
            }
            let book = ArcusSnapshot::deserialize(data)?;
            let levels = |side: Vec<[String; 2]>| {
                side.into_iter()
                    .map(|[price, size]| parse_level(&price, &size, false))
                    .collect::<Result<Vec<_>>>()
            };
            (
                book.timestamp / 1_000,
                levels(book.bids)?,
                levels(book.asks)?,
            )
        } else {
            let book = crate::exchanges::bulk::Snapshot::deserialize(data)?;
            let time = book.timestamp_for(&self.market)?;
            let [bids, asks] = book.levels.map(|side| {
                side.into_iter()
                    .map(|level| Level {
                        price: level.px,
                        contracts: level.sz,
                    })
                    .collect::<Vec<_>>()
            });
            (time, bids, asks)
        };
        ensure!(
            bids.len() <= LEVELS
                && asks.len() <= LEVELS
                && bids.iter().chain(&asks).all(|level| {
                    level.price > Decimal::ZERO && level.contracts > Decimal::ZERO
                }),
            "invalid full book depth"
        );
        let Some(time) = self.source_time(raw_ms, received) else {
            self.invalidate_full_book(snapshot);
            return Ok(Change::Clock(raw_ms.saturating_sub(received)));
        };
        if time <= self.latest_full_book_ms {
            return Ok(Change::Other);
        }
        self.set_book(time, received, bids, asks);
        self.latest_full_book_ms = time;
        self.book_from_snapshot = snapshot;
        Ok(Change::Book)
    }

    fn source_time(&self, raw: u64, received: u64) -> Option<u64> {
        Self::adjusted_time(raw, received, self.config.source_clock_ahead_bound_ms)
    }

    fn lighter_time(
        &self,
        raw: u64,
        checked_time: u64,
        received: u64,
    ) -> std::result::Result<u64, Change> {
        let correction = match self.config.lighter_clock {
            Some(policy) => self
                .lighter_clock
                .correction(policy, received)
                .ok_or(Change::ClockUnavailable)?,
            None => self.config.source_clock_ahead_bound_ms,
        };
        Self::adjusted_time(checked_time, received, correction)
            .and_then(|_| raw.checked_sub(correction).filter(|time| *time > 0))
            .ok_or_else(|| Change::Clock(checked_time.saturating_sub(received)))
    }

    fn adjusted_time(raw: u64, received: u64, correction: u64) -> Option<u64> {
        let earliest = raw.checked_sub(correction)?;
        (earliest > 0 && earliest <= received).then_some(earliest)
    }

    fn set_context(
        &mut self,
        timestamp_ms: u64,
        price: Decimal,
        raw_rate: Option<Decimal>,
        funding_price: Option<Decimal>,
        settled: Option<(u64, u64)>,
    ) -> Result<()> {
        ensure!(price > Decimal::ZERO, "invalid exchange oracle");
        if self
            .context
            .is_none_or(|old| timestamp_ms >= old.oracle.timestamp_ms)
        {
            let mode = if self.config.external_oracle && timestamp_ms > 0 {
                OracleMode::LiveExternal
            } else {
                OracleMode::Internal
            };
            self.context = Some(ContextTick {
                oracle: Oracle {
                    price,
                    timestamp_ms,
                    mode,
                },
                raw_rate,
                funding_price: funding_price.filter(|price| *price > Decimal::ZERO),
                last_settled_ms: settled.map(|v| v.0),
                raw_published_ms: settled.map(|v| v.1),
            });
        }
        Ok(())
    }
    fn set_book(&mut self, timestamp_ms: u64, received: u64, bids: Vec<Level>, asks: Vec<Level>) {
        let tradable = bids
            .first()
            .zip(asks.first())
            .is_some_and(|(b, a)| b.price < a.price)
            && bids.windows(2).all(|w| w[0].price > w[1].price)
            && asks.windows(2).all(|w| w[0].price < w[1].price);
        self.book = Some(Book {
            market: self.market.clone(),
            timestamp_ms,
            receipt_ms: Some(received),
            tradable,
            bids,
            asks,
            bounds: None,
            available_notional: Decimal::ZERO,
        });
    }
}

fn validate_time(timestamp: u64, received: u64) -> Result<()> {
    ensure!(
        timestamp > 0 && timestamp <= received,
        "missing or future source timestamp"
    );
    Ok(())
}

fn parse_level(price: &str, size: &str, allow_zero: bool) -> Result<Level> {
    let price: Decimal = price.parse()?;
    let contracts: Decimal = size.parse()?;
    let max = Decimal::from(1_000_000_000);
    ensure!(
        price > Decimal::ZERO
            && price <= max
            && contracts <= max
            && (contracts > Decimal::ZERO || (allow_zero && contracts == Decimal::ZERO)),
        "invalid public depth level"
    );
    Ok(Level { price, contracts })
}

#[derive(Deserialize)]
struct LighterLevel {
    price: String,
    size: String,
}

#[derive(Deserialize)]
struct LighterUpdate {
    nonce: u64,
    begin_nonce: u64,
    /// Matching engine publication in microseconds.
    last_updated_at: u64,
    bids: Vec<LighterLevel>,
    asks: Vec<LighterLevel>,
}

#[derive(Default)]
struct LighterDepth {
    nonce: Option<u64>,
    time: u64, // Continuity uses the venue's precision (Lighter µs, Extended ms).
    sides: [BTreeMap<Decimal, Decimal>; 2],
}

impl LighterDepth {
    fn apply(&mut self, time: u64, update: LighterUpdate, snapshot: bool) -> Result<Change> {
        ensure!(update.nonce > 0, "invalid Lighter nonce");
        if !snapshot {
            if self.nonce.is_none() {
                return Ok(Change::Other);
            }
            if self.nonce.is_some_and(|nonce| update.nonce <= nonce) {
                return Ok(Change::Other);
            }
            if self.nonce != Some(update.begin_nonce) || time < self.time {
                *self = Self::default();
                return Ok(Change::Gap);
            }
        } else {
            *self = Self::default();
        }
        for (side, levels) in self.sides.iter_mut().zip([update.bids, update.asks]) {
            for raw in levels {
                let level = parse_level(&raw.price, &raw.size, true)?;
                if level.contracts.is_zero() {
                    side.remove(&level.price);
                } else {
                    side.insert(level.price, level.contracts);
                }
            }
            ensure!(
                side.len() <= MAX_LIGHTER_LEVELS,
                "Lighter reconstructed depth exceeds limit"
            );
        }
        self.nonce = Some(update.nonce);
        self.time = time;
        Ok(Change::Book)
    }

    fn levels(&self) -> [Vec<Level>; 2] {
        let to_level = |(&price, &contracts)| Level { price, contracts };
        [
            self.sides[0]
                .iter()
                .rev()
                .take(LEVELS)
                .map(to_level)
                .collect(),
            self.sides[1].iter().take(LEVELS).map(to_level).collect(),
        ]
    }
}

pub(super) fn coinbase(payload: &Value, product: &str, received: u64) -> Result<Option<Oracle>> {
    if payload["type"] != "ticker" || payload["product_id"].as_str() != Some(product) {
        return Ok(None);
    }
    let timestamp = payload["time"]
        .as_str()
        .context("missing Coinbase event time")?;
    let timestamp_ms =
        u64::try_from(chrono::DateTime::parse_from_rfc3339(timestamp)?.timestamp_millis())?;
    validate_time(timestamp_ms, received)?;
    let field = |name: &str| -> Result<Decimal> {
        Ok(payload[name]
            .as_str()
            .context("missing Coinbase BBO")?
            .parse()?)
    };
    let (bid, ask) = (field("best_bid")?, field("best_ask")?);
    ensure!(
        bid > Decimal::ZERO && ask >= bid && ask <= Decimal::from(1_000_000_000),
        "invalid Coinbase spot BBO"
    );
    Ok(Some(Oracle {
        price: (bid + ask) / Decimal::TWO,
        timestamp_ms,
        mode: OracleMode::LiveExternal,
    }))
}
