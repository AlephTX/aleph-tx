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

#[test]
fn assume_fx_parity_is_shadow_only_and_rejected_by_all_other_modes() {
    let mk_args = |cmd: &str, rest: &[&str]| -> Vec<String> {
        ["pair_basis", cmd]
            .into_iter()
            .chain(rest.iter().copied())
            .map(str::to_owned)
            .collect()
    };

    for (mode, def_dur, def_poll) in [
        ("--shadow", 15_u64, 200_u64),
        ("--portfolio-shadow", 20, 50),
    ] {
        let (path, opts) = parse_shadow_args(&mk_args(mode, &["cfg.toml"]), def_dur, def_poll)
            .expect("default shadow args");
        assert_eq!(path, "cfg.toml");
        assert_eq!(
            opts,
            ShadowOptions {
                duration_secs: def_dur,
                poll_ms: def_poll,
                assume_fx_parity: false,
            }
        );

        let (path2, opts2) = parse_shadow_args(
            &mk_args(
                mode,
                &[
                    "cfg.toml",
                    "--duration-secs",
                    "5",
                    "--poll-ms",
                    "100",
                    "--assume-fx-parity",
                ],
            ),
            def_dur,
            def_poll,
        )
        .expect("shadow with parity");
        assert_eq!(path2, "cfg.toml");
        assert_eq!(
            opts2,
            ShadowOptions {
                duration_secs: 5,
                poll_ms: 100,
                assume_fx_parity: true,
            }
        );

        for bad in [
            &["--assume-fx-parity"][..],
            &["cfg.toml", "--assume-fx-parity", "--assume-fx-parity"],
            &["cfg.toml", "--assume-fx-parity=true"],
            &["cfg.toml", "--poll-ms", "0"],
            &["cfg.toml", "--duration-secs"],
            &["cfg.toml", "--confirm-live-canary"],
            &["cfg.toml", "--env", "live.env"],
            &["cfg.toml", "--state-dir", "./state"],
            &["cfg.toml", "--reconcile-journal"],
            &["cfg.toml", "--unknown"],
        ] {
            assert!(
                parse_shadow_args(&mk_args(mode, bad), def_dur, def_poll).is_err(),
                "{mode} {bad:?}"
            );
        }
    }

    for forbidden_mode in [
        "--check",
        "--probe",
        "--canary-preflight",
        "--canary",
        "--flatten-once",
        "--portfolio-check",
        "--portfolio-preflight",
        "--portfolio-canary",
        "--portfolio-flatten-once",
        "--matrix",
    ] {
        for flag in ["--assume-fx-parity", "--assume-fx-parity=1"] {
            let args = mk_args(
                forbidden_mode,
                &["cfg.toml", "--state-dir", "./state", flag],
            );
            assert!(
                validate_shadow_only_flags(&args).is_err(),
                "{forbidden_mode} must reject {flag}"
            );
        }
        let clean = mk_args(forbidden_mode, &["cfg.toml"]);
        assert!(
            validate_shadow_only_flags(&clean).is_ok(),
            "{forbidden_mode} without parity flag should pass"
        );
    }
}

#[test]
fn help_flags_and_e4_producer_guard_prevent_offline_smoke_failures() {
    use std::ffi::OsStr;

    assert!(USAGE.contains("pair_basis --help"));
    assert!(USAGE.contains("--portfolio-check"));
    assert!(is_help_flag(Some(OsStr::new("--help"))));
    assert!(is_help_flag(Some(OsStr::new("-h"))));
    assert!(!is_help_flag(Some(OsStr::new("--check"))));
    assert!(!is_help_flag(None));

    for non_producer_cmd in [
        None,
        Some("--help"),
        Some("-h"),
        Some("--check"),
        Some("--portfolio-check"),
    ] {
        assert!(
            !should_start_e4_producer(non_producer_cmd.map(OsStr::new)),
            "must not spawn E4 producer for {non_producer_cmd:?}"
        );
    }
    for producer_cmd in [
        "--canary",
        "--portfolio-canary",
        "--flatten-once",
        "--portfolio-preflight",
    ] {
        assert!(
            should_start_e4_producer(Some(OsStr::new(producer_cmd))),
            "must allow E4 producer for {producer_cmd}"
        );
    }
}

#[test]
fn check_modes_fail_closed_on_uncompiled_live_venues() {
    let portfolio = load_portfolio_config("config.pair_basis.canary_zero_lighter.example.toml")
        .expect("parse zero-Lighter portfolio example");
    let expanded = portfolio
        .expand_and_validate()
        .expect("validate zero-Lighter portfolio example");
    assert!(!expanded.is_empty());
    for (pair_cfg, _) in &expanded {
        assert!(ensure_compiled_venues_for_pair(pair_cfg).is_ok());
    }

    let mut cfg = expanded[0].0.clone();
    cfg.dry_run = false;
    assert!(ensure_compiled_venues_for_pair(&cfg).is_ok());

    for dry_run in [false, true] {
        cfg.dry_run = dry_run;
        cfg.primary.venue = VenueKind::Arcus;
        cfg.hedge.venue = VenueKind::Lighter;
        let lighter_res = ensure_compiled_venues_for_pair(&cfg);
        assert_eq!(lighter_res.is_ok(), cfg!(feature = "venue-lighter"));
        if let Err(err) = lighter_res {
            assert!(err.to_string().contains("venue-lighter"), "{err}");
        }

        cfg.primary.venue = VenueKind::Arcus;
        cfg.hedge.venue = VenueKind::LighterRobinhood;
        let rh_hedge_res = ensure_compiled_venues_for_pair(&cfg);
        assert_eq!(rh_hedge_res.is_ok(), cfg!(feature = "venue-lighter"));
        if let Err(err) = rh_hedge_res {
            let msg = err.to_string();
            assert!(
                msg.contains("lighter_robinhood") && msg.contains("venue-lighter"),
                "{msg}"
            );
        }

        cfg.primary.venue = VenueKind::LighterRobinhood;
        cfg.hedge.venue = VenueKind::TradeXyz;
        let rh_primary_res = ensure_compiled_venues_for_pair(&cfg);
        assert_eq!(rh_primary_res.is_ok(), cfg!(feature = "venue-lighter"));
        if let Err(err) = rh_primary_res {
            let msg = err.to_string();
            assert!(
                msg.contains("lighter_robinhood") && msg.contains("venue-lighter"),
                "{msg}"
            );
        }

        cfg.primary.venue = VenueKind::Bulk;
        cfg.hedge.venue = VenueKind::TradeXyz;
        let bulk_res = ensure_compiled_venues_for_pair(&cfg);
        assert_eq!(bulk_res.is_ok(), cfg!(feature = "venue-bulk"));
        if let Err(err) = bulk_res {
            assert!(err.to_string().contains("venue-bulk"), "{err}");
        }
    }
}
