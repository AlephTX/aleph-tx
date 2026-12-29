//! Decoder for extract_v3.go. No exchange, portfolio runtime, or private path discovery.
use super::*;
use anyhow::bail;
use rust_decimal::prelude::FromPrimitive;
use serde::Deserialize;
use std::path::Path;

const WIDTH: usize = 28 * 8;

pub(super) const DAYS: [&str; 7] = [
    "20261211", "20261216", "20261217", "20261218", "20261221", "20261223", "20261224",
];
pub(super) const SYMBOLS: [&str; 10] = [
    "AMZN", "COIN", "HOOD", "MSFT", "PLTR", "TSLA", "AMD", "GOOGL", "META", "MSTR",
];

#[derive(Clone, Copy, Deserialize)]
pub(super) struct Window {
    pub rth_start: u64,
    pub rth_close: u64,
    pub end_ms: u64,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Fx {
    pub available_ms: u64,
    pub observed_ms: u64,
    pub primary_usd: f64,
    pub hedge_usd: f64,
    pub worst_depeg_bps: Option<f64>,
}

pub(super) fn load_fx(dir: &Path, dual: bool) -> Result<Vec<Fx>> {
    let path = dir.join(if dual { "dual.ndjson" } else { "fx.ndjson" });
    if !path.try_exists()? {
        return Ok(Vec::new());
    }
    let mut last = 0;
    std::fs::read_to_string(path)?
        .lines()
        .map(|line| {
            let row: Fx = serde_json::from_str(line)?;
            ensure!(
                row.available_ms >= last
                    && row.observed_ms > 0
                    && row.observed_ms <= row.available_ms,
                "invalid FX availability"
            );
            last = row.available_ms;
            Ok(row)
        })
        .collect()
}

pub(super) fn verify_window(dir: &Path, day: &str, window: Window) -> Result<()> {
    use crate::strategy::rwa_calendar::{et_date_minute_to_utc_ms, us_equity_rth_close_minute_et};
    let d = chrono::NaiveDate::parse_from_str(day, "%Y%m%d")?;
    let close = us_equity_rth_close_minute_et(d).context("not a trading day")?;
    ensure!(
        DAYS.contains(&day)
            && Some(window.rth_start) == et_date_minute_to_utc_ms(d, 570)
            && Some(window.rth_close) == et_date_minute_to_utc_ms(d, close)
            && window.end_ms == window.rth_close + 1_800_000,
        "outside frozen development session"
    );
    let meta: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("meta.json"))?)?;
    ensure!(
        meta["start_ms"] == window.rth_start && meta["end_ms"] == window.end_ms,
        "window mismatch"
    );
    for (j, sym) in SYMBOLS.iter().enumerate() {
        let p = &meta["pairs"][j + 6]["pair"];
        ensure!(
            p["id"] == format!("arcus_xyz_{}", sym.to_ascii_lowercase()),
            "unexpected v3 pair at index {}",
            j + 6
        );
        for (key, value) in [
            ("route", "arcus_trade_xyz".to_owned()),
            ("primary_mkt", format!("{sym}-USD")),
            ("hedge_mkt", format!("xyz:{sym}")),
        ] {
            if let Some(v) = p.get(key) {
                ensure!(v == &value, "v3 market mismatch");
            }
        }
    }
    Ok(())
}

fn field(row: &[u8], i: usize) -> f64 {
    f64::from_le_bytes(
        row[i * 8..(i + 1) * 8]
            .try_into()
            .expect("validated fixed width"),
    )
}
fn timestamp(x: f64) -> Result<u64> {
    ensure!(
        (1.0..9_007_199_254_740_992.0).contains(&x) && x.fract() == 0.0,
        "invalid v3 timestamp"
    );
    Ok(x as u64)
}
fn amount(row: &[u8], i: usize) -> Result<Decimal> {
    Decimal::from_f64(field(row, i))
        .filter(|n| *n > Decimal::ZERO)
        .context("invalid v3 price or size")
}

/// One pair at a time. Both arms share immutable byte arrays, never a mutable feed cursor.
#[derive(Clone)]
pub(super) struct Tape(Arc<Vec<u8>>);
impl Tape {
    pub fn new(bytes: Vec<u8>) -> Result<Self> {
        ensure!(bytes.len().is_multiple_of(WIDTH), "truncated v3 stream");
        let mut last = 0;
        for row in bytes.as_chunks::<WIDTH>().0 {
            let at = timestamp(field(row, 0))?;
            ensure!(at >= last, "out-of-order v3 availability");
            last = at;
        }
        Ok(Self(Arc::new(bytes)))
    }
    pub fn count(&self) -> usize {
        self.0.len() / WIDTH
    }
    pub fn cursor(&self, primary: bool) -> Cursor {
        Cursor {
            tape: self.clone(),
            index: 0,
            last_ms: 0,
            book: None,
            depth_limit: if primary { 250 } else { 500 },
            depth_until: 0,
        }
    }
}

pub(super) struct Cursor {
    tape: Tape,
    index: usize,
    last_ms: u64,
    book: Option<NormalizedLegBook>,
    depth_limit: u64,
    depth_until: u64,
}
impl Cursor {
    pub fn read(&mut self, now: u64) -> Result<Option<NormalizedLegBook>> {
        ensure!(now >= self.last_ms, "attempted replay rewind");
        self.last_ms = now;
        let bytes = self.tape.0.as_slice();
        let prev = self.index;
        while self.index < bytes.len() && field(&bytes[self.index..], 0) <= now as f64 {
            self.index += WIDTH;
        }
        if self.index != prev {
            let row = &bytes[self.index - WIDTH..self.index];
            self.book = None;
            self.depth_until = 0;
            match field(row, 26) {
                -1.0 => return Ok(None),
                0.0 | 1.0 | 2.0 | 3.0 => {}
                _ => bail!("invalid v3 depth provenance"),
            }
            let rx = timestamp(field(row, 24))?;
            ensure!(
                rx <= field(row, 0) as u64,
                "v3 receipt is newer than availability"
            );
            let mut b = NormalizedLegBook::from_l1(
                timestamp(field(row, 1))?,
                rx,
                amount(row, 2)?,
                amount(row, 3)?,
                amount(row, 4)?,
                amount(row, 5)?,
            )?;
            if field(row, 26) == 1.0 {
                let source = timestamp(field(row, 6))?;
                let receipt = timestamp(field(row, 7))?;
                ensure!(receipt <= field(row, 0) as u64, "future depth receipt");
                self.depth_until =
                    (receipt + self.depth_limit).min(source + self.depth_limit + 1000);
                if source <= now && now <= self.depth_until {
                    for (offset, levels) in [(8, &mut b.bids), (10, &mut b.asks)] {
                        for i in (offset..24).step_by(4) {
                            if field(row, i) == 0.0 && field(row, i + 1) == 0.0 {
                                break;
                            }
                            let px = amount(row, i)?;
                            let qty = amount(row, i + 1)?;
                            let last = levels[levels.len() - 1].0;
                            ensure!(
                                if offset == 8 { px < last } else { px > last },
                                "nonmonotone v3 depth"
                            );
                            levels.push((px, qty));
                        }
                    }
                }
            }
            self.book = Some(b);
        }
        if now > self.depth_until
            && let Some(b) = &mut self.book
        {
            b.bids.truncate(1);
            b.asks.truncate(1);
        }
        Ok(self.book.clone())
    }
}
