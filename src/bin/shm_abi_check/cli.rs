use super::{NUM_EXCHANGES, NUM_SYMBOLS, inspect_shm, parse_args, stress_inspect_shm};
use aleph_tx::shm_reader as config;
use anyhow::Result;

pub(super) fn run() -> Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if args == ["--exchange-slots"] {
        let slots = serde_json::json!({
            "num_exchanges": NUM_EXCHANGES,
            "slots": {
                "hyperliquid": config::EXCH_HYPERLIQUID,
                "lighter": config::EXCH_LIGHTER,
                "edgex": config::EXCH_EDGEX,
                "01": config::EXCH_01,
                "backpack": config::EXCH_BACKPACK,
                "binance": config::EXCH_BINANCE,
                "arcus": config::EXCH_ARCUS,
                "lighter_robinhood": config::EXCH_LIGHTER_ROBINHOOD,
                "entropy": config::EXCH_ENTROPY,
                "tradexyz": config::EXCH_TRADEXYZ,
                "extended": config::EXCH_EXTENDED,
            },
        });
        serde_json::to_writer(std::io::stdout().lock(), &slots)?;
    } else {
        let args = parse_args(args)?;
        if args.stress_reads.is_some() {
            let report = stress_inspect_shm(&args, NUM_SYMBOLS)?;
            serde_json::to_writer(std::io::stdout().lock(), &report)?;
        } else {
            let report = inspect_shm(&args)?;
            serde_json::to_writer(std::io::stdout().lock(), &report)?;
        }
    }
    println!();
    Ok(())
}
