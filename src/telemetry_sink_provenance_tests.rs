//! Compile-time build provenance tests for `telemetry_sink`.

use super::*;

#[test]
fn build_provenance_helpers_are_consistent_and_non_empty() {
    let commit = build_git_commit();
    let profile = build_profile();
    let (prov_commit, prov_profile) = build_provenance();

    assert_eq!(prov_commit, commit);
    assert_eq!(prov_profile, profile);
    assert_eq!(commit, env!("ALEPH_GIT_COMMIT"));
    assert_eq!(profile, env!("ALEPH_BUILD_PROFILE"));
    assert!(!commit.is_empty());
    assert!(!profile.is_empty());
    assert!(commit.is_ascii() && !commit.chars().any(char::is_whitespace));
    assert!(profile.is_ascii() && !profile.chars().any(char::is_whitespace));
}

#[tokio::test]
async fn session_record_embeds_git_commit_and_build_profile() {
    let dir = std::env::temp_dir().join(format!("aleph-prov-{}", uuid::Uuid::new_v4()));
    let info = SessionInfo {
        session_id: "prov-s1".into(),
        network: "Testnet".into(),
        exchange: "lighter".into(),
        symbol: "ETH".into(),
        market_id: 0,
        account: 7,
        hedge_account: Some("0x0000000000000000000000000000000000000001".into()),
    };

    let sink = TelemetrySink::open(&dir, &info).unwrap();
    sink.stopped().await.unwrap();

    let text = std::fs::read_to_string(dir.join("prov-s1.jsonl")).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();

    let lines: Vec<serde_json::Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["type"], "session");
    assert_eq!(lines[0]["session_id"], "prov-s1");
    assert_eq!(lines[0]["exchange"], "lighter");
    assert_eq!(lines[0]["git_commit"], build_git_commit());
    assert_eq!(lines[0]["build_profile"], build_profile());
    assert_eq!(lines[1]["type"], "stopped");
}

#[tokio::test]
async fn json_session_record_also_embeds_build_provenance() {
    let dir = std::env::temp_dir().join(format!("aleph-prov-json-{}", uuid::Uuid::new_v4()));
    let meta = serde_json::json!({
        "session_id": "prov-basis",
        "exchange": "arcus_lighter_basis",
        "network": "Mainnet",
        "symbol": "NVDA",
        "market_id": 12,
    });

    let sink = TelemetrySink::open_record(&dir, "prov-basis", &meta).unwrap();
    sink.stopped().await.unwrap();

    let text = std::fs::read_to_string(dir.join("prov-basis.jsonl")).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();

    let first: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert_eq!(first["type"], "session");
    assert_eq!(first["session_id"], "prov-basis");
    assert_eq!(first["exchange"], "arcus_lighter_basis");
    assert_eq!(first["git_commit"], build_git_commit());
    assert_eq!(first["build_profile"], build_profile());
}

#[tokio::test]
async fn json_session_record_prevents_duplicate_or_spoofed_provenance_keys() {
    let dir = std::env::temp_dir().join(format!("aleph-prov-dedup-{}", uuid::Uuid::new_v4()));
    let meta = serde_json::json!({
        "session_id": "prov-dedup",
        "type": "spoofed_type",
        "ts_ms": 0,
        "git_commit": "deadbeef0000",
        "build_profile": "spoofed",
        "exchange": "lighter",
    });

    let sink = TelemetrySink::open_record(&dir, "prov-dedup", &meta).unwrap();
    sink.stopped().await.unwrap();

    let text = std::fs::read_to_string(dir.join("prov-dedup.jsonl")).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();

    let first_line = text.lines().next().unwrap();
    assert_eq!(first_line.matches("\"git_commit\"").count(), 1);
    assert_eq!(first_line.matches("\"build_profile\"").count(), 1);
    assert_eq!(first_line.matches("\"type\"").count(), 1);
    assert_eq!(first_line.matches("\"ts_ms\"").count(), 1);
    let parsed: serde_json::Value = serde_json::from_str(first_line).unwrap();
    assert_eq!(parsed["type"], "session");
    assert_eq!(parsed["git_commit"], build_git_commit());
    assert_eq!(parsed["build_profile"], build_profile());
    assert!(parsed["ts_ms"].as_u64().unwrap_or(0) > 0);
}
