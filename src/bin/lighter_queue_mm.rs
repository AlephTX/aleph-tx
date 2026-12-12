//! Dedicated **Track 03 (`QueuePriorityMmEngine`, Lighter Robinhood / Core)** supervised runner.
//!
//! Run with `--check`, `--shadow`, `--canary-preflight`, `--canary`, or `--flatten-once`.

use anyhow::Result;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    aleph_tx::runtime::runners::lighter_queue::run_cli(&args).await
}
