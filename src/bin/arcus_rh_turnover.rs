//! Dedicated **Method 2 (`Arcus Passive PostOnly Maker x Lighter-RH Standard Taker Hedge`)**
//! Runner (`--check`, `--probe-public`, `--replay`, `--shadow`, `--canary-preflight`, `--canary`).
//!
//! Fail-closed safety separation:
//!   - `--check <config.toml>`: offline TOML & topology validation.
//!   - `--probe-public`: zero-credential read-only Arcus + Lighter-RH BBO & REST latency probe.
//!   - `--replay <config.toml> --tape <jsonl> [--strict-through-prob P]`: offline deterministic replay.
//!   - `--shadow <config.toml> [--duration-secs N]`: zero-credential read-only public/SHM shadow loop.
//!   - `--canary-preflight <config.toml> --env <env_file>`: read-only preflight check (ZERO orders).
//!   - `--canary <config.toml> --env <env_file> --confirm-live-canary`: guarded small-notional live canary.

use anyhow::Result;
use std::env;

#[tokio::main]
async fn main() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init();
    let args: Vec<String> = env::args().skip(1).collect();
    aleph_tx::runtime::runners::arcus_rh::run_cli(&args).await
}
