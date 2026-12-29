//! Real single-pair loop, simulated legs, no exchange connection.
use super::*;
use crate::runtime::venue_port::{
    VenueAccountState, VenueKind, VenueMarketSpec, VenueOrderReq, VenueOrderResult,
    adapters::SimVenuePort,
};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::pair_basis::test_support::{test_cfg, test_spec};
use async_trait::async_trait;

struct Leg {
    sim: SimVenuePort,
    fault: u16,
    stop: ShutdownLatch,
    wait_for_retry: bool,
}

#[async_trait]
impl VenuePort for Leg {
    fn spec(&self) -> &VenueMarketSpec {
        self.sim.spec()
    }
    async fn fetch_book(&self, ms: u64) -> Result<NormalizedLegBook> {
        NormalizedLegBook::from_l1(ms, ms, 100.into(), 10.into(), 101.into(), 10.into())
    }
    async fn fetch_account(&self, ms: u64) -> Result<VenueAccountState> {
        let st = self.sim.fetch_account(ms).await?;
        if self.fault != 0 {
            match self.sim.account_queries() {
                2 => {
                    if !self.wait_for_retry {
                        self.stop.trigger();
                    }
                    bail!("synthetic HTTP {}", self.fault);
                }
                3 if self.wait_for_retry => self.stop.trigger(),
                _ => (),
            }
        }
        Ok(st)
    }
    async fn cancel_all(&self) -> Result<usize> {
        self.sim.cancel_all().await
    }
    async fn submit_order(&self, _: &VenueOrderReq) -> Result<VenueOrderResult> {
        panic!("flat pair must not submit")
    }
}

#[tokio::test(start_paused = true)]
async fn single_shutdown_inherits_active_reconcile_429_only_on_affected_family() -> Result<()> {
    for (shared, errors, expired, blocked) in [
        (false, [429, 0], false, [true, false]),
        (false, [0, 429], false, [false, true]),
        (false, [401, 429], false, [false, true]),
        (false, [429, 429], false, [true, true]),
        (true, [0, 429], false, [true, true]),
        (false, [500, 0], false, [false, false]),
        (false, [429, 0], true, [false, false]),
    ] {
        let primary = if shared {
            test_spec(VenueKind::Entropy, "io:NVDA")
        } else {
            test_spec(VenueKind::Arcus, "NVDA-USD")
        };
        let mut cfg = test_cfg(
            "single_stop",
            primary,
            test_spec(VenueKind::TradeXyz, "xyz:NVDA"),
        );
        cfg.dry_run = false;
        let stop = ShutdownLatch::new();
        let p = SimVenuePort::new(cfg.primary.clone(), 500.)?;
        let h = SimVenuePort::new(cfg.hedge.clone(), 500.)?;
        let leg = |sim, fault| Leg {
            sim,
            fault,
            stop: stop.clone(),
            wait_for_retry: expired,
        };
        let opts = PairBasisRunOptions {
            state_dir: std::env::temp_dir().join(format!("single-stop-{}", uuid::Uuid::new_v4())),
            confirm_live_canary: true,
            poll_ms: 50,
            reconcile_interval_ms: 10,
            max_duration_secs: Some(5),
            ..Default::default()
        };
        let result = run_guarded_pair_loop(
            cfg,
            leg(p.clone(), errors[0]),
            leg(h.clone(), errors[1]),
            &opts,
            stop.clone(),
            |ms| Some(FxQuote::new(1., 1., ms)),
        )
        .await;
        std::fs::remove_dir_all(&opts.state_dir)?;
        assert!(stop.is_triggered());
        assert_eq!(
            result.is_err(),
            blocked.contains(&true),
            "{errors:?}/{expired}"
        );
        for (sim, locked) in [p, h].into_iter().zip(blocked) {
            assert_eq!(
                sim.cancel_calls(),
                usize::from(!locked),
                "{errors:?}/{expired}"
            );
            if locked {
                assert_eq!(sim.account_queries(), 2);
            }
        }
    }
    Ok(())
}
