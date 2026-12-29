use super::*;
use std::collections::BTreeMap;

#[test]
fn build_feeder_command_filters_secrets_and_extra_lanes() {
    let mut env = HashMap::from([
        (
            "LIGHTER_PRIVATE_KEY".into(),
            Zeroizing::new("synthetic-lighter-key".into()),
        ),
        (
            "LIGHTER_CANCEL_PRIVATE_KEY".into(),
            Zeroizing::new("synthetic-cancel-key".into()),
        ),
        (HEDGE_KEY.into(), Zeroizing::new("synthetic-hl-key".into())),
        (
            HEDGE_ACCOUNT.into(),
            Zeroizing::new("0x0000000000000000000000000000000000000001".into()),
        ),
    ]);
    let cmd = build_feeder_command(
        Path::new("true"),
        Path::new("/tmp/config.toml"),
        Path::new("/tmp/ipc"),
        &env,
    );
    let envs: BTreeMap<_, _> = cmd
        .as_std()
        .get_envs()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.map(|s| s.to_string_lossy().into_owned()),
            )
        })
        .collect();
    assert!(
        envs.get("LIGHTER_PRIVATE_KEY")
            .and_then(|v| v.as_deref())
            .is_some()
    );
    assert!(
        envs.get("ALEPH_FEEDER_CONFIG")
            .and_then(|v| v.as_deref())
            .is_some()
    );
    assert!(
        envs.get("ALEPH_SHM_DIR")
            .and_then(|v| v.as_deref())
            .is_some()
    );
    assert_eq!(
        envs.get(FEEDER_METRICS_ADDR).and_then(|v| v.as_deref()),
        Some("off")
    );
    assert_eq!(envs.get("LIGHTER_CANCEL_PRIVATE_KEY"), Some(&None));
    assert_eq!(envs.get(HEDGE_KEY), Some(&None));
    assert_eq!(envs.get(HEDGE_ACCOUNT), Some(&None));
    assert_eq!(envs.get("ALEPH_SHM"), Some(&None));
    assert_eq!(envs.get("ALEPH_FEEDER_PUBLIC_ONLY"), Some(&None));

    env.insert(
        FEEDER_METRICS_ADDR.into(),
        Zeroizing::new("127.0.0.1:19101".into()),
    );
    let cmd_custom = build_feeder_command(
        Path::new("true"),
        Path::new("/tmp/config.toml"),
        Path::new("/tmp/ipc"),
        &env,
    );
    let custom_metrics = cmd_custom
        .as_std()
        .get_envs()
        .find(|(k, _)| *k == FEEDER_METRICS_ADDR)
        .and_then(|(_, v)| v);
    assert_eq!(
        custom_metrics.and_then(|v| v.to_str()),
        Some("127.0.0.1:19101")
    );
}

#[tokio::test]
async fn spawn_feeder_process_drops_builder_and_spawns_cleanly() {
    let env = HashMap::from([(
        "LIGHTER_PRIVATE_KEY".into(),
        Zeroizing::new("synthetic-lighter-key".into()),
    )]);
    let mut child = spawn_feeder_process(
        Path::new("true"),
        Path::new("/tmp/config.toml"),
        Path::new("/tmp/ipc"),
        env,
    )
    .unwrap();
    assert!(child.wait().await.unwrap().success());
}
