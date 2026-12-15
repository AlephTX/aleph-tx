use super::*;

const MODES: [&str; 2] = ["--flatten-once", "--portfolio-flatten-once"];

fn parse(mode: &str, flags: &[&str]) -> Result<Option<PairPortfolioFlattenOptions>> {
    let args = ["pair_basis", mode, "mock.toml"]
        .into_iter()
        .chain(flags.iter().copied())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    flatten_options(&args)
}

#[test]
fn attestation_requires_explicit_target_ticket_and_reconcile() {
    let base = [
        "--env",
        "mock.env",
        "--state-dir",
        "./state",
        "--confirm-live-canary",
    ];
    let flags = [
        "--reconcile-journal",
        "--attest-unwitnessed-terminal",
        "first",
        "--reason",
        "TICKET-01",
    ];
    for mode in MODES {
        let options =
            |extra: &[&str]| parse(mode, &[&base[..], extra].concat()).map(Option::unwrap);
        let defaults = options(&[]).unwrap();
        assert!(defaults.confirm_live_canary);
        assert_eq!(defaults.state_dir, PathBuf::from("./state"));
        assert_eq!(defaults.env_files, ["mock.env"]);
        assert!(!defaults.reconcile_journal);
        assert!(defaults.attestation.is_none());
        assert!(options(&flags[..1]).unwrap().attestation.is_none());
        assert!(options(&flags[1..]).is_err());
        assert!(options(&flags[..3]).is_err());
        assert!(options(&flags[3..]).is_err());
        let more = |id| [&flags[..], &["--attest-unwitnessed-terminal", id]].concat();
        assert!(options(&more("first")).is_err());
        assert!(options(&[&flags[..], &["--reason", "OTHER"]].concat()).is_err());
        let opts = options(&more("second")).unwrap();
        assert!(opts.reconcile_journal);
        let (ids, reason) = opts.attestation.unwrap();
        assert_eq!(ids, BTreeSet::from(["first".into(), "second".into()]));
        assert_eq!(reason, "TICKET-01");
    }
}

#[test]
fn flatten_rejects_missing_duplicate_and_mixed_flags() {
    for mode in ["--canary", "--portfolio-canary"] {
        assert!(parse(mode, &["--reconcile-ms", "500"]).unwrap().is_none());
    }
    for mode in MODES {
        let base = ["--state-dir", "./state", "--confirm-live-canary"];
        assert!(parse(mode, &base[..2]).is_err());
        assert!(parse(mode, &base[2..]).is_err());
        for extra in [
            &["--confirm-live-canary"][..],
            &["--reconcile-journal", "--reconcile-journal"],
            &["--env"],
            &["--env-optional", "--reconcile-journal"],
            &["--reason"],
            &[
                "--reconcile-journal",
                "--attest-unwitnessed-terminal",
                "--reason",
                "ticket",
            ],
            &["--reconcile-journal=1"],
            &["--canary"],
            &["--portfolio-canary"],
            &["--flatten-once"],
            &["--portfolio-flatten-once"],
            &["--unknown"],
        ] {
            assert!(
                parse(mode, &[&base[..], extra].concat()).is_err(),
                "{mode} {extra:?}"
            );
        }
        let missing_config = [
            "pair_basis",
            mode,
            "--state-dir",
            "./state",
            "--confirm-live-canary",
        ]
        .map(str::to_owned);
        assert!(flatten_options(&missing_config).is_err());
    }
    for mode in [
        "--canary",
        "--portfolio-canary",
        "--check",
        "--portfolio-shadow",
        "--matrix",
    ] {
        assert!(parse(mode, &[]).unwrap().is_none());
        for flag in [
            "--flatten-once",
            "--portfolio-flatten-once",
            "--reason",
            "--attest-unwitnessed-terminal",
            "--reconcile-journal",
        ] {
            assert!(parse(mode, &[flag]).is_err());
        }
    }
}

#[test]
fn pair_basis_write_modes_require_one_explicit_state_dir() {
    for mode in [
        "--canary",
        "--portfolio-canary",
        "--flatten-once",
        "--portfolio-flatten-once",
    ] {
        let parse = |options: &[&str]| {
            let args: Vec<_> = ["pair_basis", mode, "config.toml"]
                .into_iter()
                .chain(options.iter().copied())
                .map(str::to_owned)
                .collect();
            required_state_dir(&args)
        };
        for bad in [
            &[][..],
            &["--state-dir"],
            &["--state-dir", ""],
            &["--state-dir", " "],
            &["--state-dir", "--confirm-live-canary"],
            &["--state-dir", " --bad"],
            &["--state-dir", "one", "--state-dir", "two"],
            &["--state-dir", "one", "--state-dir"],
            &["--state-dir=one", "--state-dir", "two"],
        ] {
            assert!(parse(bad).is_err(), "{mode}: {bad:?}");
        }
        for path in ["./isolated state", "/var/lib/aleph-tx-pair-basis"] {
            assert_eq!(
                parse(&["--state-dir", path, "--confirm-live-canary"]).unwrap(),
                PathBuf::from(path)
            );
        }
    }
}
