use aleph_tx::order_budget::SharedPortfolioGrossLedger;
use std::time::{SystemTime, UNIX_EPOCH};

#[test]
fn open_cleans_orphan_tmp_files_for_target_ledger_only() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "aleph_ledger_tmp_gc_{}_{}",
        std::process::id(),
        nanos
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let ledger_path = dir.join("portfolio.json");
    let orphan_tmp = dir.join("portfolio.json.tmp.99999.0");
    let unrelated_tmp = dir.join("other_ledger.json.tmp.1.0");
    std::fs::write(&orphan_tmp, b"partial").unwrap();
    std::fs::write(&unrelated_tmp, b"keep-me").unwrap();

    let ledger = SharedPortfolioGrossLedger::open(&ledger_path).unwrap();
    assert!(ledger.path().exists(), "initialized ledger must exist");
    assert!(
        !orphan_tmp.exists(),
        "orphan .tmp.* must be removed on open"
    );
    assert!(unrelated_tmp.exists(), "unrelated .tmp.* must survive");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rate_limit_detector_matches_cumulative_requests_without_false_positives() {
    use aleph_tx::order_budget::looks_like_rate_limit_error;
    assert!(looks_like_rate_limit_error(
        "Too many cumulative requests sent (100 > 90)"
    ));
    assert!(!looks_like_rate_limit_error("Order rejected: invalid tick"));
}
