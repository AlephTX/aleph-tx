//! Dedicated `Arcus Core (Level 0 Equity) <-> Lighter Core (Standard 0/0 bps)`
//! SequentialBounded Basis Arbitrage Runner.
//!
//! Safety separation (`HOLD` by default):
//!   - `--check <config.toml>`: offline TOML, fee-gate, and venue capability check.
//!   - `--shadow <config.toml> [--duration-secs N] [--env <file>]`: read-only shadow loop.
//!   - `--canary-preflight <config.toml> --env <env_file>`: read-only preflight check.
//!   - `--canary <config.toml> --env <env_file> --confirm-live-canary`: guarded live runner.
//!   - `--flatten-once <config.toml> --env <env_file> --confirm-live-canary`: one-shot flatten.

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
    aleph_tx::runtime::runners::arcus_lighter::run_cli(&args).await
}
