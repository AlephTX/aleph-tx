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

pub(crate) fn parse_arcus_corporate_actions(
    body: &str,
    arcus_symbol: &str,
    close_hour_utc: u32,
    close_minute_utc: u32,
    fallback_announced_ms: i64,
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
        if !matched_sym {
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
        .unwrap_or(fallback_announced_ms);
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
