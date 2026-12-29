//! Hyperliquid L1 `agentSetAbstraction` action (`i` = disabled/Standard, `u` = unifiedAccount, `p` = portfolioMargin).

use super::model::{AssetContext, PerpMeta};
use super::{HyperliquidInfo, HyperliquidTrading, SubmissionError};
use anyhow::{Result, bail, ensure};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::str::FromStr;

/// Lightweight funding + oracle metadata parsed directly from `metaAndAssetCtxs` without
/// querying `perpDexs` (saves 20 REST weight per HIP-3 refresh and omits `asset_id`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HlAssetContextMeta {
    pub(crate) name: String,
    pub(crate) oracle_price: Decimal,
    pub(crate) hourly_funding: Decimal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HyperliquidAbstractionMode {
    Disabled,
    UnifiedAccount,
    PortfolioMargin,
}

impl HyperliquidAbstractionMode {
    /// Parse CLI or API abstraction strings (`disabled`/`standard`/`i`, `unifiedAccount`/`u`, `portfolioMargin`/`p`).
    pub fn from_cli_str(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "disabled" | "standard" | "default" | "i" => Ok(Self::Disabled),
            "unifiedaccount" | "unified_account" | "unified" | "u" => Ok(Self::UnifiedAccount),
            "portfoliomargin" | "portfolio_margin" | "portfolio" | "p" => Ok(Self::PortfolioMargin),
            other => bail!(
                "unsupported Hyperliquid abstraction mode '{other}'; expected disabled|standard|unifiedAccount|portfolioMargin"
            ),
        }
    }

    pub const fn wire_code(self) -> &'static str {
        match self {
            Self::Disabled => "i",
            Self::UnifiedAccount => "u",
            Self::PortfolioMargin => "p",
        }
    }

    pub const fn api_name(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::UnifiedAccount => "unifiedAccount",
            Self::PortfolioMargin => "portfolioMargin",
        }
    }
}

/// Wire field order matters for EIP-712 MessagePack hashing: `type`, `abstraction`.
#[derive(Debug, Clone, Serialize)]
pub struct AgentSetAbstractionAction {
    #[serde(rename = "type")]
    kind: &'static str,
    pub abstraction: &'static str,
}

impl AgentSetAbstractionAction {
    pub const fn new(mode: HyperliquidAbstractionMode) -> Self {
        Self {
            kind: "agentSetAbstraction",
            abstraction: mode.wire_code(),
        }
    }
}

/// Wire field order matters for EIP-712 MessagePack hashing: `type`, `asset`, `isCross`, `leverage`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateLeverageAction {
    #[serde(rename = "type")]
    kind: &'static str,
    pub asset: u32,
    pub is_cross: bool,
    pub leverage: u32,
}

impl UpdateLeverageAction {
    pub fn new(asset: u32, is_cross: bool, leverage: u32) -> Result<Self> {
        ensure!(leverage > 0, "Hyperliquid leverage must be >= 1");
        Ok(Self {
            kind: "updateLeverage",
            asset,
            is_cross,
            leverage,
        })
    }
}

/// Wire field order matters for EIP-712 MessagePack hashing: `type`, `asset`, `isBuy`, `ntli`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateIsolatedMarginAction {
    #[serde(rename = "type")]
    kind: &'static str,
    pub asset: u32,
    pub is_buy: bool,
    pub ntli: i64,
}

impl UpdateIsolatedMarginAction {
    pub fn new(asset: u32, ntli_usd_micros: i64) -> Result<Self> {
        ensure!(
            ntli_usd_micros != 0,
            "Hyperliquid updateIsolatedMargin ntli must be non-zero"
        );
        Ok(Self {
            kind: "updateIsolatedMargin",
            asset,
            is_buy: true,
            ntli: ntli_usd_micros,
        })
    }
}

impl HyperliquidInfo {
    /// Fetch per-market funding + oracle context via `metaAndAssetCtxs` alone (weight 20; no
    /// `perpDexs` lookup) for non-trading metadata refreshers.
    pub(crate) async fn asset_contexts(
        &self,
        dex: Option<&str>,
    ) -> Result<Vec<HlAssetContextMeta>> {
        let dex = dex.unwrap_or("");
        let (meta, contexts): (PerpMeta, Vec<AssetContext>) = self
            .info(serde_json::json!({"type": "metaAndAssetCtxs", "dex": dex}))
            .await?;
        ensure!(
            meta.universe.len() == contexts.len(),
            "Hyperliquid metaAndAssetCtxs length mismatch"
        );
        let mut out = Vec::with_capacity(meta.universe.len());
        for (asset, ctx) in meta.universe.into_iter().zip(contexts) {
            ensure!(
                !asset.name.is_empty(),
                "Hyperliquid asset name must not be empty"
            );
            ensure!(
                if dex.is_empty() {
                    !asset.name.contains(':')
                } else {
                    asset
                        .name
                        .strip_prefix(dex)
                        .is_some_and(|suffix| suffix.starts_with(':') && suffix.len() > 1)
                },
                "Hyperliquid asset name does not match requested dex namespace"
            );
            let oracle_price = Decimal::from_str(ctx.oracle_px.trim())?;
            let hourly_funding = Decimal::from_str(ctx.funding.trim())?;
            ensure!(
                oracle_price > Decimal::ZERO,
                "Hyperliquid oracle price must be positive"
            );
            out.push(HlAssetContextMeta {
                name: asset.name,
                oracle_price,
                hourly_funding,
            });
        }
        Ok(out)
    }

    /// Read the configured leverage even for a flat account. HIP-3 coins include the DEX prefix.
    pub(crate) async fn isolated_leverage(&self, account: &str, coin: &str) -> Result<u32> {
        #[derive(Deserialize)]
        struct ActiveAssetData {
            user: String,
            coin: String,
            leverage: Leverage,
        }
        #[derive(Deserialize)]
        struct Leverage {
            #[serde(rename = "type")]
            mode: String,
            value: u32,
        }

        super::validate_hex(account, 20)?;
        let data: ActiveAssetData = self
            .info(serde_json::json!({"type": "activeAssetData", "user": account, "coin": coin}))
            .await
            .map_err(|_| anyhow::anyhow!("Hyperliquid activeAssetData unavailable or invalid"))?;
        ensure!(
            data.user.eq_ignore_ascii_case(account) && data.coin == coin,
            "Hyperliquid activeAssetData account or market mismatch"
        );
        ensure!(
            data.leverage.mode == "isolated" && data.leverage.value > 0,
            "Hyperliquid activeAssetData does not confirm positive isolated leverage"
        );
        Ok(data.leverage.value)
    }

    /// Entry checks need positive evidence that the requested market exists, even
    /// when no markets in a DEX require isolated margin. Keep the legacy set API
    /// below independent of these stricter requirements.
    pub(crate) async fn perp_margin_limits(
        &self,
        dex: &str,
    ) -> Result<BTreeMap<String, (u32, bool)>> {
        #[derive(Default, Deserialize)]
        #[serde(rename_all = "camelCase")]
        enum MarginMode {
            #[default]
            Normal,
            NoCross,
            StrictIsolated,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Asset {
            name: String,
            max_leverage: u32,
            // The native DEX omits these two fields on ordinary cross-capable assets.
            #[serde(default)]
            only_isolated: bool,
            #[serde(default)]
            margin_mode: MarginMode,
        }
        #[derive(Deserialize)]
        struct Meta {
            universe: Vec<Asset>,
        }

        let meta: Meta = self
            .info(serde_json::json!({"type": "meta", "dex": dex}))
            .await
            .map_err(|_| anyhow::anyhow!("Hyperliquid margin metadata unavailable or invalid"))?;
        let mut limits = BTreeMap::new();
        for asset in meta.universe {
            let isolated = asset.only_isolated || !matches!(asset.margin_mode, MarginMode::Normal);
            ensure!(
                !asset.name.is_empty()
                    && asset.max_leverage > 0
                    && limits
                        .insert(asset.name, (asset.max_leverage, isolated))
                        .is_none(),
                "invalid or duplicate Hyperliquid margin metadata"
            );
        }
        Ok(limits)
    }

    /// Returns the set of coin names on `dex` whose metadata marks them `onlyIsolated` / `noCross`.
    pub async fn only_isolated_coins(&self, dex: Option<&str>) -> Result<HashSet<String>> {
        let dex = dex.unwrap_or("");
        let meta: serde_json::Value = self
            .info(serde_json::json!({"type": "meta", "dex": dex}))
            .await?;
        let mut out = HashSet::new();
        if let Some(universe) = meta.get("universe").and_then(|v| v.as_array()) {
            for item in universe {
                let only_iso = item
                    .get("onlyIsolated")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                    || item
                        .get("marginMode")
                        .and_then(|v| v.as_str())
                        .is_some_and(|m| m.eq_ignore_ascii_case("noCross"));
                if only_iso && let Some(name) = item.get("name").and_then(|v| v.as_str()) {
                    out.insert(name.to_owned());
                }
            }
        }
        Ok(out)
    }
}

impl HyperliquidTrading {
    pub(super) async fn send_default_action<T: Serialize>(
        &self,
        action: &T,
        allowed_resp: &'static str,
        err_label: &'static str,
    ) -> Result<()> {
        let prepared = self.prepare(action, "default", 0, None).await?;
        self.record_live_action_weight(1, "default");
        let unc = |e: reqwest::Error| SubmissionError::Uncertain(e.to_string());
        let response = prepared
            .client
            .info
            .client
            .execute(prepared.request)
            .await
            .map_err(unc)?;
        let status = response.status();
        if !status.is_success() {
            return Err(SubmissionError::Uncertain(format!("HTTP {status}")).into());
        }
        let body = response.text().await.map_err(unc)?;
        let value: serde_json::Value = serde_json::from_str(&body)
            .map_err(|_| SubmissionError::Uncertain("Invalid JSON response".to_owned()))?;
        if value["status"] == "err" {
            return Err(SubmissionError::Rejected(
                value["response"]
                    .as_str()
                    .unwrap_or("Unspecified error")
                    .to_owned(),
            )
            .into());
        }
        let resp_type = value["response"]["type"].as_str().unwrap_or("");
        if value["status"] != "ok" || (resp_type != "default" && resp_type != allowed_resp) {
            return Err(SubmissionError::Uncertain(err_label.to_owned()).into());
        }
        Ok(())
    }

    /// Switch account abstraction via an approved API agent wallet (`"i"` = Standard/disabled).
    pub async fn agent_set_abstraction(&self, mode: HyperliquidAbstractionMode) -> Result<()> {
        let action = AgentSetAbstractionAction::new(mode);
        self.send_default_action(
            &action,
            "agentSetAbstraction",
            "Unexpected agentSetAbstraction envelope",
        )
        .await
    }

    /// Update cross/isolated leverage for a perpetual asset ID (e.g. `2x` isolated on `onlyIsolated` HIP-3 markets).
    pub async fn update_leverage(&self, asset: u32, is_cross: bool, leverage: u32) -> Result<()> {
        let action = UpdateLeverageAction::new(asset, is_cross, leverage)?;
        self.send_default_action(
            &action,
            "updateLeverage",
            "Unexpected updateLeverage envelope",
        )
        .await
    }

    /// Add (positive `ntli_usd_micros`) or remove (negative) USDC margin on an open isolated position.
    pub async fn update_isolated_margin(&self, asset: u32, ntli_usd_micros: i64) -> Result<()> {
        let action = UpdateIsolatedMarginAction::new(asset, ntli_usd_micros)?;
        self.send_default_action(
            &action,
            "updateIsolatedMargin",
            "Unexpected updateIsolatedMargin envelope",
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exchanges::hyperliquid::action_hash;
    use serde_json::json;

    const SAMPLE_NONCE: u64 = 1_740_000_000_000;

    #[test]
    fn abstraction_modes_parse_and_match_python_sdk_msgpack_and_hash_vectors() {
        let cases = [
            (
                HyperliquidAbstractionMode::Disabled,
                "i",
                "disabled",
                "82a474797065b36167656e745365744162737472616374696f6eab6162737472616374696f6ea169",
                "3b064ee7706044bffb84185938b141ada33c5bc47b82ef51da8616ca379b687a",
            ),
            (
                HyperliquidAbstractionMode::UnifiedAccount,
                "u",
                "unifiedAccount",
                "82a474797065b36167656e745365744162737472616374696f6eab6162737472616374696f6ea175",
                "c035d374d7165d6787f495022da277f21df812c9888fc84105104cb6698042c5",
            ),
            (
                HyperliquidAbstractionMode::PortfolioMargin,
                "p",
                "portfolioMargin",
                "82a474797065b36167656e745365744162737472616374696f6eab6162737472616374696f6ea170",
                "c76a00c8e69a0a46bbd721fb3b778de803193d57d4bf14f10a96c98f2b184bb0",
            ),
        ];
        for (mode, wire, api, expected_mp, expected_hash) in cases {
            assert_eq!(mode.wire_code(), wire);
            assert_eq!(mode.api_name(), api);
            let act = AgentSetAbstractionAction::new(mode);
            assert_eq!(
                serde_json::to_value(&act).unwrap(),
                json!({"type": "agentSetAbstraction", "abstraction": wire})
            );
            let mp = rmp_serde::to_vec_named(&act).unwrap();
            assert_eq!(hex::encode(&mp), expected_mp);
            assert_eq!(
                hex::encode(action_hash(&act, None, SAMPLE_NONCE, None).unwrap()),
                expected_hash
            );
        }
        assert_eq!(
            HyperliquidAbstractionMode::from_cli_str("standard").unwrap(),
            HyperliquidAbstractionMode::Disabled
        );
        assert_eq!(
            HyperliquidAbstractionMode::from_cli_str("unifiedAccount").unwrap(),
            HyperliquidAbstractionMode::UnifiedAccount
        );
        assert_eq!(
            HyperliquidAbstractionMode::from_cli_str("default").unwrap(),
            HyperliquidAbstractionMode::Disabled
        );
        assert!(HyperliquidAbstractionMode::from_cli_str("dexAbstraction").is_err());
        assert!(HyperliquidAbstractionMode::from_cli_str("unknown").is_err());
    }

    #[test]
    fn update_leverage_and_isolated_margin_actions_match_hl_wire_schema() {
        assert!(UpdateLeverageAction::new(110_086, false, 0).is_err());
        assert!(UpdateIsolatedMarginAction::new(110_086, 0).is_err());

        let lev = UpdateLeverageAction::new(110_086, false, 2).unwrap();
        assert_eq!(
            serde_json::to_value(&lev).unwrap(),
            json!({"type": "updateLeverage", "asset": 110_086, "isCross": false, "leverage": 2})
        );
        let h1 = action_hash(&lev, None, SAMPLE_NONCE, None).unwrap();
        assert_eq!(h1.len(), 32);

        let margin = UpdateIsolatedMarginAction::new(110_086, 15_000_000).unwrap();
        assert_eq!(
            serde_json::to_value(&margin).unwrap(),
            json!({"type": "updateIsolatedMargin", "asset": 110_086, "isBuy": true, "ntli": 15_000_000})
        );
        let h2 = action_hash(&margin, None, SAMPLE_NONCE, None).unwrap();
        assert_ne!(h1, h2);
    }
}
