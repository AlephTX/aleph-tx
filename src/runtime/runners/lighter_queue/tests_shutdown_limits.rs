use super::super::super::live::flatten_once_with_api;
use super::*;

async fn shutdown(
    once: bool,
    cfg: &LighterQueueMmConfig,
    api: &MockVenueApi,
) -> Result<serde_json::Value> {
    if once {
        flatten_once_with_api(cfg, api, &ManualClock::new(START), false).await
    } else {
        one_tick_shutdown(cfg, api).await
    }
}

#[tokio::test]
async fn shutdown_limits_stop_cancel_and_order_polling_before_another_read() {
    for once in [false, true] {
        for cancel in [false, true] {
            let dir = temp_dir("cancel_limited");
            let cfg = sample_config(&dir);
            let api = MockVenueApi::new(50.0, (690.0, 690.2));
            {
                let mut st = api.state.lock();
                let err = anyhow::anyhow!("429").context("mock");
                if cancel {
                    st.cancel_error = Some(err);
                } else {
                    if !once {
                        st.order_counts.push_back(Ok(0)); // startup
                    }
                    st.order_counts.push_back(Err(err));
                }
            }
            assert!(shutdown(once, &cfg, &api).await.is_err());
            let st = api.state.lock();
            assert_eq!(st.cancel_all_calls, 1);
            assert_eq!(st.order_reads, usize::from(!once) + usize::from(!cancel));
            assert_eq!(st.position_reads, usize::from(!once));
            assert_eq!(st.iocs, 0);
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

#[tokio::test]
async fn shutdown_limits_stop_after_one_ioc_and_preserve_ambiguous_intents() {
    for once in [false, true] {
        for ambiguous in [false, true] {
            let dir = temp_dir("ioc_limited");
            let cfg = sample_config(&dir);
            let api = MockVenueApi::new(50.0, (690.0, 690.2));
            {
                let mut st = api.state.lock();
                st.position = 0.04;
                if !once {
                    st.positions.push_back(Ok(0.0)); // startup
                }
                st.ioc_outcome = Some(if ambiguous {
                    PlaceOutcome::Uncertain {
                        coi: None,
                        message: "unclassified HTTP 429".into(),
                    }
                } else {
                    PlaceOutcome::RateLimited {
                        coi: None,
                        retry_after_ms: 1500,
                        message: "limited".into(),
                    }
                });
            }
            let err = shutdown(once, &cfg, &api).await.unwrap_err();
            assert!(format!("{err:#}").contains("rate limited"), "{err:#}");
            let st = api.state.lock();
            assert_eq!(st.iocs, 1);
            assert_eq!(st.position_reads, 2);
            assert_eq!(st.order_reads, 2 + usize::from(!once));
            if !once {
                let log = std::fs::read_to_string(&cfg.journal_path).unwrap();
                assert!(log.contains("\"event\":\"shutdown_unverified\""));
                assert!(!log.contains("\"event\":\"clean_shutdown\""));
                assert_eq!(log.contains("intent_cancelled_locally"), !ambiguous);
            }
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}
