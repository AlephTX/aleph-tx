//! Dedicated `Arcus <-> Hyperliquid HIP-3 (xyz)` Basis Arbitrage Runner (`Step 1` & `Step 3`).
//!
//! Safety separation:
//!   - `--check <config.toml>`: offline TOML & venue topology check.
//!   - `--probe-public`: read-only public latency (`p50/p95/min` ms) & spread/depth/funding probe.
//!   - `--shadow <config.toml>`: zero-credential read-only shadow engine loop.
//!   - `--canary-preflight <config.toml> --env <env_file>`: read-only agent/account/journal check.
//!   - `--canary <config.toml> --env <env_file> --confirm-live-canary`: guarded small-notional live runner.
//!   - `--manual-unlock <config.toml> --reason <text>`: explicit operator sticky-halt unlock.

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
    aleph_tx::runtime::runners::arcus_xyz::run_cli(&args).await
}
