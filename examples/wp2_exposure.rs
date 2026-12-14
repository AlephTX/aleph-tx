//! Offline only. Pre-register the manifest's digest separately from the native NDJSON input.
//! cargo run --offline --locked --example wp2_exposure -- MANIFEST SHA256 < TAPE
use aleph_tx::strategy::{
    basis_replay::{BasisReplayConfig, wp2},
    relative_value::MarketTerms,
};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::io::{self, BufRead};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    config: BasisReplayConfig,
    core_market_id: std::num::NonZeroU16,
    legs: [MarketTerms; 2],
    tape_sha256: String,
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let bytes = std::fs::read(args.next().context("expected manifest")?)?;
    ensure!(
        args.next().context("expected manifest digest")? == hex::encode(Sha256::digest(&bytes))
            && args.next().is_none(),
        "wrong manifest"
    );
    let m: Manifest = serde_json::from_slice(&bytes)?;
    let mut input = io::stdin().lock();
    let mut buf = String::new();
    input.read_line(&mut buf)?;
    let header: serde_json::Value = serde_json::from_str(&buf)?;
    ensure!(
        header["pair"]["legs"] == serde_json::to_value(&m.legs)?,
        "terms mismatch"
    );
    let mut digest = Sha256::new();
    digest.update(buf.as_bytes());
    let frames = std::iter::from_fn(|| {
        buf.clear();
        match input.read_line(&mut buf) {
            Ok(0) => None,
            Err(e) => Some(Err(e.into())),
            Ok(_) => {
                digest.update(buf.as_bytes());
                Some(serde_json::from_str(&buf).context("invalid native frame"))
            }
        }
    });
    let result = wp2::replay(&m.config, &m.legs, m.core_market_id, frames)?;
    ensure!(
        hex::encode(digest.finalize()) == m.tape_sha256,
        "wrong native input"
    );
    serde_json::to_writer(io::stdout().lock(), &result)?;
    Ok(())
}
