//! Dedicated `Entropy (io: HIP-3 0.30/0.90 bps) <-> Lighter Core (Standard 0/0 bps)`
//! SequentialBounded Basis Arbitrage Runner.
//!
//! Safety separation (`HOLD` by default):
//!   - `--check <config.toml>`: offline TOML, fee-gate, and venue capability check.
//!   - `--shadow <config.toml> [--duration-secs N] [--env <file>]`: zero-credential read-only shadow loop.
//!   - `--canary-preflight <config.toml> --env <env_file>`: read-only agent/account/growthMode/L1-isolation/feed/journal check.
//!   - `--canary <config.toml> --env <env_file> --confirm-live-canary`: guarded small-notional live runner.

use anyhow::Result;
use std::env;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    let args: Vec<String> = env::args().skip(1).collect();
    aleph_tx::runtime::runners::entropy_lighter::run_cli(&args).await
}
