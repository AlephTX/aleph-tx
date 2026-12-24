//! Startup host-clock and Lighter venue-clock skew preflight for `lighter_inventory_mm`.

use aleph_exec::ExecutionIntentKind;
use aleph_tx::exchanges::hyperliquid::Network;
use aleph_tx::lighter_trading::LighterDomain;
use aleph_tx::runtime::clock_guard::{
    ChronyHostClockProbe, HostClockConfig, HostClockGuard, HostClockPolicy, HostClockProbe,
    VenueClockSample, VenueClockSkewConfig, VenueClockSkewGuard, parse_http_date_unix_ms,
};
use anyhow::{Context, Result, bail};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const VENUE_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const LIGHTER_USER_AGENT: &str = "AlephTX/5.0";
/// Maximum tolerated wall-vs-monotonic clock step (ms) during a single startup probe RTT.
const MAX_PROBE_WALL_STEP_MS: u64 = 500;

fn unix_now_ms() -> Result<u64> {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock precedes Unix epoch")?;
    u64::try_from(dur.as_millis()).context("system clock milliseconds overflow u64")
}

/// Evaluate host clock sync (`chronyc`) and an already-sampled venue HTTP `Date` header.
pub(crate) fn evaluate_startup_clocks<P: HostClockProbe>(
    network: Network,
    host_probe: P,
    venue_date_header: Option<&str>,
    local_t0_unix_ms: u64,
    local_t1_unix_ms: u64,
    rtt_ms: u64,
) -> Result<()> {
    let policy = match network {
        Network::Mainnet => HostClockPolicy::FailClosed,
        Network::Testnet => HostClockPolicy::WarnIfUnavailable,
    };
    let host_cfg = HostClockConfig {
        policy,
        ..HostClockConfig::default()
    };
    let mut host_guard = HostClockGuard::new(host_cfg, host_probe)
        .map_err(|err| anyhow::anyhow!("invalid host clock guard config: {err}"))?;
    let mono_ns = 1_000_000_u64;
    let _ = host_guard.refresh_now(mono_ns);
    host_guard
        .allows_intent(ExecutionIntentKind::RiskIncreasingEntry, mono_ns)
        .map_err(|block| anyhow::anyhow!("startup host clock preflight blocked: {block}"))?;

    let Some(wall_elapsed_ms) = local_t1_unix_ms.checked_sub(local_t0_unix_ms) else {
        bail!(
            "system wall clock stepped backwards during Lighter clock probe (t0={local_t0_unix_ms}ms > t1={local_t1_unix_ms}ms)"
        );
    };
    if wall_elapsed_ms.abs_diff(rtt_ms) > MAX_PROBE_WALL_STEP_MS {
        bail!(
            "system wall clock jumped during Lighter clock probe (wall_elapsed={wall_elapsed_ms}ms vs mono_rtt={rtt_ms}ms > max step {MAX_PROBE_WALL_STEP_MS}ms)"
        );
    }

    let Some(raw_date) = venue_date_header else {
        if network == Network::Mainnet {
            bail!("Lighter REST startup clock probe missing HTTP Date header on Mainnet");
        }
        tracing::warn!(
            "Lighter Testnet startup clock probe omitted HTTP Date header; skipping venue skew gate"
        );
        return Ok(());
    };

    let venue_unix_ms = parse_http_date_unix_ms(raw_date)
        .map_err(|err| anyhow::anyhow!("Lighter startup clock probe invalid Date header: {err}"))?;
    let local_midpoint_unix_ms = local_t0_unix_ms.saturating_add(wall_elapsed_ms / 2);
    let mut venue_guard = VenueClockSkewGuard::new(VenueClockSkewConfig::default())
        .map_err(|err| anyhow::anyhow!("invalid venue clock guard config: {err}"))?;
    venue_guard.record_sample(VenueClockSample {
        venue_unix_ms,
        local_midpoint_unix_ms,
        rtt_ms,
        sampled_mono_ns: mono_ns,
    });
    venue_guard
        .allows_intent(ExecutionIntentKind::RiskIncreasingEntry, mono_ns)
        .map_err(|block| {
            anyhow::anyhow!("startup Lighter venue clock preflight blocked: {block}")
        })?;
    Ok(())
}

/// Probe host NTP sync (`chronyc`) and Lighter REST server time before opening a supervised session.
pub(crate) async fn verify_startup_clocks(domain: LighterDomain, market_id: i64) -> Result<()> {
    let network = domain.network();
    let base = domain.rest_url().trim_end_matches('/');
    let url = format!("{base}/api/v1/orderBooks?market_id={market_id}");
    let http = reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(VENUE_PROBE_TIMEOUT)
        .timeout(VENUE_PROBE_TIMEOUT)
        .user_agent(LIGHTER_USER_AGENT)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .context("build Lighter clock preflight HTTP client")?;
    let t0_unix_ms = unix_now_ms()?;
    let t0_mono = Instant::now();
    let resp = http
        .get(&url)
        .send()
        .await
        .with_context(|| format!("Lighter startup clock probe GET {url}"))?;
    let rtt_ms = u64::try_from(t0_mono.elapsed().as_millis()).unwrap_or(u64::MAX);
    let t1_unix_ms = unix_now_ms()?;
    if !resp.status().is_success() {
        bail!(
            "Lighter startup clock probe returned HTTP {}",
            resp.status().as_u16()
        );
    }
    let date_header = resp
        .headers()
        .get(reqwest::header::DATE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    tokio::task::spawn_blocking(move || {
        evaluate_startup_clocks(
            network,
            ChronyHostClockProbe::default(),
            date_header.as_deref(),
            t0_unix_ms,
            t1_unix_ms,
            rtt_ms,
        )
    })
    .await
    .context("host clock preflight task failed")??;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aleph_tx::runtime::clock_guard::{
        HostClockProbeError, HostClockSnapshot, MockHostClockProbe,
    };

    fn healthy_host(offset_ms: f64) -> MockHostClockProbe {
        MockHostClockProbe::with_snapshot(HostClockSnapshot {
            offset_ms,
            root_dispersion_ms: 0.5,
            stratum: 2,
            leap_status: "Normal".to_owned(),
            sampled_mono_ns: 1_000_000,
        })
    }

    #[test]
    fn startup_clock_preflight_accepts_healthy_mainnet_and_rejects_skew_or_missing_date() {
        let venue_date = "Sat, 12 Dec 2026 06:50:00 GMT";
        let venue_ms = 1_797_058_200_000_u64;

        // Healthy mainnet host + venue within 1s skew -> Ok.
        assert!(
            evaluate_startup_clocks(
                Network::Mainnet,
                healthy_host(1.5),
                Some(venue_date),
                venue_ms + 400,
                venue_ms + 520,
                120,
            )
            .is_ok()
        );

        // Skewed host clock (120ms > 50ms) fails closed on Mainnet.
        assert!(
            evaluate_startup_clocks(
                Network::Mainnet,
                healthy_host(120.0),
                Some(venue_date),
                venue_ms,
                venue_ms + 50,
                50,
            )
            .is_err()
        );

        // Unavailable chronyc fails closed on Mainnet, allowed with warning on Testnet.
        let missing_chrony = || {
            MockHostClockProbe::with_error(HostClockProbeError::Unavailable(
                "chronyc missing".into(),
            ))
        };
        assert!(
            evaluate_startup_clocks(
                Network::Mainnet,
                missing_chrony(),
                Some(venue_date),
                venue_ms,
                venue_ms + 50,
                50,
            )
            .is_err()
        );
        assert!(
            evaluate_startup_clocks(
                Network::Testnet,
                missing_chrony(),
                Some(venue_date),
                venue_ms,
                venue_ms + 50,
                50,
            )
            .is_ok()
        );

        // Skewed venue clock (+12s) fails closed on BOTH Mainnet and Testnet.
        for net in [Network::Mainnet, Network::Testnet] {
            assert!(
                evaluate_startup_clocks(
                    net,
                    healthy_host(0.5),
                    Some(venue_date),
                    venue_ms + 12_000,
                    venue_ms + 12_050,
                    50,
                )
                .is_err(),
                "skewed venue clock must fail closed on {net:?}"
            );
        }

        // Mid-probe wall-clock forward step (+15s) or backward rollback (-15s) fails closed on both networks.
        for net in [Network::Mainnet, Network::Testnet] {
            assert!(
                evaluate_startup_clocks(
                    net,
                    healthy_host(0.5),
                    Some(venue_date),
                    venue_ms,
                    venue_ms + 15_400,
                    400,
                )
                .is_err(),
                "mid-probe forward wall step must fail closed on {net:?}"
            );
            assert!(
                evaluate_startup_clocks(
                    net,
                    healthy_host(0.5),
                    Some(venue_date),
                    venue_ms,
                    venue_ms.saturating_sub(15_000),
                    400,
                )
                .is_err(),
                "mid-probe backward wall step must fail closed on {net:?}"
            );
        }

        // Missing Date header fails closed on Mainnet, warns on Testnet.
        assert!(
            evaluate_startup_clocks(
                Network::Mainnet,
                healthy_host(0.5),
                None,
                venue_ms,
                venue_ms + 50,
                50,
            )
            .is_err()
        );
        assert!(
            evaluate_startup_clocks(
                Network::Testnet,
                healthy_host(0.5),
                None,
                venue_ms,
                venue_ms + 50,
                50,
            )
            .is_ok()
        );

        // Stalled HTTP probe RTT (4_000ms > 3_000ms) fails closed.
        assert!(
            evaluate_startup_clocks(
                Network::Mainnet,
                healthy_host(0.5),
                Some(venue_date),
                venue_ms,
                venue_ms + 4_000,
                4_000,
            )
            .is_err()
        );
    }
}
