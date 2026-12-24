use crate::strategy::arcus_xyz_basis::{ArcusXyzBasisConfig, ArcusXyzBasisEngine};
use crate::strategy::slow_band::CorporateActionGuard;
use anyhow::{Context, Result, bail};
use std::time::Duration;

pub(crate) fn corporate_action_http_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .user_agent("AlephTX/Arcus")
        .build()?)
}

fn parse_corp_action_ts_ms(value: &serde_json::Value) -> Option<i64> {
    if let Some(ms) = value.as_i64() {
        return Some(ms);
    }
    if let Some(ms) = value.as_u64().and_then(|v| i64::try_from(v).ok()) {
        return Some(ms);
    }
    let s = value.as_str()?.trim();
    if let Ok(ms) = s.parse::<i64>() {
        return Some(ms);
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp_millis());
    }
    if let Some(prefix) = s.get(..10)
        && let Ok(d) = chrono::NaiveDate::parse_from_str(prefix, "%Y-%m-%d")
        && let Some(ndt) = d.and_hms_opt(0, 0, 0)
    {
        return Some(
            chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(ndt, chrono::Utc)
                .timestamp_millis(),
        );
    }
    None
}

fn parse_corp_action_ex_date(value: &serde_json::Value) -> Option<chrono::NaiveDate> {
    let s = value.as_str()?.trim();
    let prefix = s.get(..10).unwrap_or(s);
    chrono::NaiveDate::parse_from_str(prefix, "%Y-%m-%d").ok()
}

fn symbol_matches_arcus(candidate: &str, arcus_symbol: &str) -> bool {
    let cand = candidate.trim();
    let target = arcus_symbol.trim();
    if cand.is_empty() || target.is_empty() {
        return false;
    }
    if cand.eq_ignore_ascii_case(target) {
        return true;
    }
    let cand_base = cand.split(['-', '/']).next().unwrap_or(cand);
    let target_base = target.split(['-', '/']).next().unwrap_or(target);
    cand_base.eq_ignore_ascii_case(target_base)
}

/// Post-execution safety cooldown (`1 hour`) after an effective corporate-action timestamp
/// before treating a past `CONFIRMED` record as historical and unlocking the market.
const POST_EFFECTIVE_COOLDOWN_MS: i64 = 3_600_000;

fn corporate_action_is_historical(
    obj: &serde_json::Map<String, serde_json::Value>,
    now_ms: i64,
) -> bool {
    if let Some(effective_ms) = ["splitTime", "split_time", "effectiveTime", "effective_time"]
        .into_iter()
        .filter_map(|k| obj.get(k).and_then(parse_corp_action_ts_ms))
        .max()
    {
        return now_ms >= effective_ms.saturating_add(POST_EFFECTIVE_COOLDOWN_MS);
    }
    if let Some(ex_date) = [
        "exDate",
        "ex_date",
        "effectiveDate",
        "effective_date",
        "cutoffDate",
    ]
    .into_iter()
    .filter_map(|k| obj.get(k).and_then(parse_corp_action_ex_date))
    .next()
        && let Some(next_day) = ex_date.succ_opt()
        && let Some(ndt) = next_day.and_hms_opt(0, 0, 0)
    {
        let unlock_ms =
            chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(ndt, chrono::Utc)
                .timestamp_millis();
        return now_ms >= unlock_ms;
    }
    false
}

pub(crate) fn parse_arcus_corporate_actions(
    body: &str,
    arcus_symbol: &str,
    close_hour_utc: u32,
    close_minute_utc: u32,
    now_ms: i64,
) -> Result<Option<CorporateActionGuard>> {
    let root: serde_json::Value =
        serde_json::from_str(body).context("parse Arcus /v1/corporateActions JSON")?;
    let items = if let Some(arr) = root.as_array() {
        arr
    } else if let Some(arr) = root.get("corporateActions").and_then(|v| v.as_array()) {
        arr
    } else if let Some(arr) = root.get("actions").and_then(|v| v.as_array()) {
        arr
    } else if let Some(arr) = root.get("data").and_then(|v| v.as_array()) {
        arr
    } else {
        bail!("Arcus /v1/corporateActions response missing array payload");
    };

    let mut earliest: Option<CorporateActionGuard> = None;
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        if let Some(status) = obj.get("status").and_then(|v| v.as_str())
            && matches!(
                status.trim().to_ascii_uppercase().as_str(),
                "CANCELLED" | "CANCELED" | "COMPLETED" | "SETTLED" | "EXPIRED"
            )
        {
            continue;
        }
        let matched_sym = [
            "symbol",
            "market",
            "marketDisplayName",
            "ticker",
            "baseAsset",
        ]
        .into_iter()
        .filter_map(|k| obj.get(k).and_then(|v| v.as_str()))
        .any(|s| symbol_matches_arcus(s, arcus_symbol));
        if !matched_sym || corporate_action_is_historical(obj, now_ms) {
            continue;
        }
        let announced_at_ms = [
            "announcedAtMs",
            "announced_at_ms",
            "announcedAt",
            "announced_at",
            "announcementDate",
        ]
        .into_iter()
        .filter_map(|k| obj.get(k).and_then(parse_corp_action_ts_ms))
        .next()
        .unwrap_or(now_ms);
        let action_kind = ["kind", "type", "actionType", "corporateActionType"]
            .into_iter()
            .filter_map(|k| obj.get(k).and_then(|v| v.as_str()))
            .map(str::trim)
            .find(|s| !s.is_empty())
            .unwrap_or("split")
            .to_ascii_lowercase();

        let guard = if let Some(force_flat_at_ms) =
            ["forceFlatAtMs", "cutoffAtMs", "force_flat_at_ms"]
                .into_iter()
                .filter_map(|k| obj.get(k).and_then(parse_corp_action_ts_ms))
                .next()
        {
            Some(CorporateActionGuard {
                symbol: arcus_symbol.to_string(),
                action_kind,
                announced_at_ms,
                force_flat_at_ms,
            })
        } else {
            let ex_date = [
                "exDate",
                "ex_date",
                "effectiveDate",
                "effective_date",
                "cutoffDate",
            ]
            .into_iter()
            .filter_map(|k| obj.get(k).and_then(parse_corp_action_ex_date))
            .next();
            ex_date.and_then(|d| {
                CorporateActionGuard::split_for_ex_date(
                    arcus_symbol,
                    announced_at_ms,
                    d,
                    close_hour_utc,
                    close_minute_utc,
                )
                .map(|mut g| {
                    g.action_kind = action_kind;
                    g
                })
            })
        };

        if let Some(g) = guard {
            let replace = earliest
                .as_ref()
                .is_none_or(|cur| g.force_flat_at_ms < cur.force_flat_at_ms);
            if replace {
                earliest = Some(g);
            }
        }
    }
    Ok(earliest)
}

fn select_earlier_corporate_action(
    a: Option<CorporateActionGuard>,
    b: Option<CorporateActionGuard>,
) -> Option<CorporateActionGuard> {
    match (a, b) {
        (Some(x), Some(y)) => {
            if x.force_flat_at_ms <= y.force_flat_at_ms {
                Some(x)
            } else {
                Some(y)
            }
        }
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

pub(crate) struct CorporateActionTracker {
    client: reqwest::Client,
    base_url: String,
    last_poll_ms: Option<i64>,
    cached_guard: Option<CorporateActionGuard>,
}

impl CorporateActionTracker {
    pub(crate) fn new(
        client: reqwest::Client,
        base_url: impl Into<String>,
        cfg: &ArcusXyzBasisConfig,
    ) -> Self {
        let static_guard = cfg.corporate_actions.build_static_guard(&cfg.arcus_symbol);
        Self {
            client,
            base_url: base_url.into(),
            last_poll_ms: None,
            cached_guard: static_guard,
        }
    }

    pub(crate) async fn poll_once(
        &mut self,
        cfg: &ArcusXyzBasisConfig,
        engine: &mut ArcusXyzBasisEngine,
        now_ms: i64,
    ) -> Result<Option<CorporateActionGuard>> {
        self.last_poll_ms = Some(now_ms);
        let static_guard = cfg.corporate_actions.build_static_guard(&cfg.arcus_symbol);
        if !cfg.corporate_actions.enabled {
            self.cached_guard = static_guard.clone();
            engine.set_corporate_action(static_guard.clone());
            return Ok(static_guard);
        }
        let url = format!(
            "{}/v1/corporateActions",
            self.base_url.trim_end_matches('/')
        );
        let res = self.client.get(&url).send().await;
        match res {
            Ok(resp) => {
                let status = resp.status();
                if !status.is_success() {
                    let err = anyhow::anyhow!(
                        "Arcus GET /v1/corporateActions returned HTTP {}",
                        status.as_u16()
                    );
                    if cfg.corporate_actions.fail_closed_on_fetch_error {
                        return Err(err);
                    }
                    let merged =
                        select_earlier_corporate_action(self.cached_guard.clone(), static_guard);
                    engine.set_corporate_action(merged.clone());
                    return Err(err);
                }
                let body = resp
                    .text()
                    .await
                    .context("read Arcus /v1/corporateActions body")?;
                let remote_guard = parse_arcus_corporate_actions(
                    &body,
                    &cfg.arcus_symbol,
                    cfg.corporate_actions.close_hour_utc,
                    cfg.corporate_actions.close_minute_utc,
                    now_ms,
                )?;
                let merged = select_earlier_corporate_action(remote_guard, static_guard);
                self.cached_guard = merged.clone();
                engine.set_corporate_action(merged.clone());
                Ok(merged)
            }
            Err(e) => {
                let err = anyhow::Error::new(e).context("request Arcus /v1/corporateActions");
                if cfg.corporate_actions.fail_closed_on_fetch_error {
                    return Err(err);
                }
                let merged =
                    select_earlier_corporate_action(self.cached_guard.clone(), static_guard);
                engine.set_corporate_action(merged.clone());
                Err(err)
            }
        }
    }

    pub(crate) async fn refresh_if_due(
        &mut self,
        cfg: &ArcusXyzBasisConfig,
        engine: &mut ArcusXyzBasisEngine,
        now_ms: i64,
    ) -> Result<Option<CorporateActionGuard>> {
        let due = self.last_poll_ms.is_none_or(|prev| {
            now_ms.saturating_sub(prev)
                >= i64::try_from(cfg.corporate_actions.poll_interval_ms).unwrap_or(i64::MAX)
        });
        if !due {
            return Ok(self.cached_guard.clone());
        }
        self.poll_once(cfg, engine, now_ms).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIVE_SNDK_HISTORICAL_SPLIT_JSON: &str = r#"{"corporateActions":[{"id":"CA-1SQHZ20K51TSZYEA","marketId":33,"marketDisplayName":"SNDK-USD","type":"SPLIT","status":"CONFIRMED","exDate":"2026-11-20","effectiveTime":"2026-11-20T01:05:00Z","splitTime":"2026-11-20T01:06:18Z"}]}"#;

    fn ts_ms(rfc3339: &str) -> i64 {
        chrono::DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .timestamp_millis()
    }

    #[test]
    fn historical_confirmed_split_is_active_before_and_during_cooldown_then_unlocks() {
        // Before split (day before exDate): guard MUST be active.
        let before = parse_arcus_corporate_actions(
            LIVE_SNDK_HISTORICAL_SPLIT_JSON,
            "SNDK-USD",
            20,
            55,
            ts_ms("2026-11-19T20:00:00Z"),
        )
        .unwrap();
        assert!(before.is_some(), "upcoming split must arm guard");

        // 24 minutes after splitTime (inside 1h post-effective cooldown): guard MUST remain active.
        let during_cooldown = parse_arcus_corporate_actions(
            LIVE_SNDK_HISTORICAL_SPLIT_JSON,
            "SNDK-USD",
            20,
            55,
            ts_ms("2026-11-20T01:30:00Z"),
        )
        .unwrap();
        assert!(
            during_cooldown.is_some(),
            "post-effective cooldown must remain armed"
        );

        // After 1h cooldown (and 24 days later): historical CONFIRMED split MUST NOT lock out SNDK.
        let unlocked = parse_arcus_corporate_actions(
            LIVE_SNDK_HISTORICAL_SPLIT_JSON,
            "SNDK-USD",
            20,
            55,
            ts_ms("2026-12-14T17:00:00Z"),
        )
        .unwrap();
        assert!(
            unlocked.is_none(),
            "historical completed split must not permanently disable trading"
        );
    }

    #[test]
    fn ex_date_only_action_remains_active_through_ex_date_and_unlocks_next_utc_day() {
        let payload = r#"{"corporateActions":[{"marketDisplayName":"NVDA-USD","type":"SPLIT","status":"CONFIRMED","exDate":"2026-11-20"}]}"#;
        assert!(
            parse_arcus_corporate_actions(
                payload,
                "NVDA-USD",
                20,
                55,
                ts_ms("2026-11-20T23:59:59Z"),
            )
            .unwrap()
            .is_some()
        );
        assert!(
            parse_arcus_corporate_actions(
                payload,
                "NVDA-USD",
                20,
                55,
                ts_ms("2026-11-21T00:00:00Z"),
            )
            .unwrap()
            .is_none()
        );
    }
}
