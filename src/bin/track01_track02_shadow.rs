//! Read-only shadow and JSONL replay runner for Track 01 (`01_quant_profit`),
//! Track 02 (`02_hedge_arbitrage`), and Track 03 (`03_incentive_turnover`).
//!
//! Strictly decoupled from exchange execution clients: never signs, submits,
//! or cancels live orders.

use anyhow::Result;
use std::env;

fn main() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    aleph_tx::runtime::runners::shadow::run_cli(&args)
}
