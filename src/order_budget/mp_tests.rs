//! Multi-process shared portfolio gross ledger unit tests split from `order_budget.rs`.

use super::{PortfolioCapDecision, SharedPortfolioGrossLedger, SharedPortfolioGrossState};

#[test]
fn shared_portfolio_gross_ledger_worker() {
    let Ok(path) = std::env::var("ALEPH_MP_PORTFOLIO_LEDGER") else {
        return;
    };
    let slot_id = std::env::var("ALEPH_MP_SLOT_ID").unwrap();
    let add_usd: f64 = std::env::var("ALEPH_MP_ADD_USD").unwrap().parse().unwrap();
    let cap_usd: f64 = std::env::var("ALEPH_MP_CAP_USD").unwrap().parse().unwrap();
    let ledger = SharedPortfolioGrossLedger::open(path).unwrap();
    let dec = ledger
        .try_reserve_entry(&slot_id, 0.0, add_usd, cap_usd, 30_000)
        .unwrap();
    println!("PORTFOLIO_DECISION {}", u8::from(dec.is_allowed()));
}

#[test]
fn multiprocess_shared_portfolio_gross_ledger_strictly_bounds_500_cap() {
    let dir = std::env::temp_dir().join(format!("aleph-mp-pcap-{}", uuid::Uuid::new_v4()));
    let ledger_path = dir.join("shared_portfolio_gross.json");
    let ledger = SharedPortfolioGrossLedger::open(&ledger_path).unwrap();
    let exe = std::env::current_exe().unwrap();

    let spawn_batch = |range: std::ops::Range<u32>| -> u32 {
        let children: Vec<_> = range
            .map(|idx| {
                std::process::Command::new(&exe)
                    .args([
                        "--exact",
                        "order_budget::mp_tests::shared_portfolio_gross_ledger_worker",
                        "--nocapture",
                    ])
                    .env("ALEPH_MP_PORTFOLIO_LEDGER", &ledger_path)
                    .env("ALEPH_MP_SLOT_ID", format!("sym_{idx}"))
                    .env("ALEPH_MP_ADD_USD", "100.0")
                    .env("ALEPH_MP_CAP_USD", "500.0")
                    .stdout(std::process::Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        children
            .into_iter()
            .map(|ch| {
                let out = ch.wait_with_output().unwrap();
                assert!(out.status.success(), "portfolio worker failed: {out:?}");
                String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .find(|l| l.starts_with("PORTFOLIO_DECISION "))
                    .unwrap()
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .parse::<u32>()
                    .unwrap()
            })
            .sum()
    };

    let allowed = spawn_batch(0..12);
    assert_eq!(allowed, 5, "exact 5/12 processes allowed under $500 cap");
    assert!((ledger.total_reserved_gross_usd().unwrap() - 500.0).abs() < 1e-6);

    // Simulated crashed slot (`dead_pid_slot`) MUST stay reserved fail-closed until reconciled.
    assert!(
        ledger
            .try_reserve_entry("extra_sym", 0.0, 100.0, 500.0, 30_100)
            .unwrap()
            == PortfolioCapDecision::Blocked {
                current_total_usd: 500.0,
                requested_add_usd: 100.0,
                cap_usd: 500.0,
            }
    );

    // Two slots close back to flat via sync_slot_gross -> exactly 2 more $100 entries fit.
    let raw_state: SharedPortfolioGrossState =
        serde_json::from_str(&std::fs::read_to_string(&ledger_path).unwrap()).unwrap();
    let occupied: Vec<String> = raw_state.slots.keys().take(2).cloned().collect();
    let mut cleared = 0u32;
    for sid in &occupied {
        ledger.sync_slot_gross(sid, 0.0, 0.0, 30_300).unwrap();
        cleared += 1;
    }
    assert_eq!(cleared, 2);

    let next_allowed = spawn_batch(20..24);
    assert_eq!(next_allowed, 2);
    assert!((ledger.total_reserved_gross_usd().unwrap() - 500.0).abs() < 1e-6);

    let _ = std::fs::remove_dir_all(&dir);
}
