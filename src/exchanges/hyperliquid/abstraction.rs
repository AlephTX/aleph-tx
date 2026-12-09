//! Hyperliquid L1 `agentSetAbstraction` action (`i` = disabled/Standard, `u` = unifiedAccount, `p` = portfolioMargin).

use super::{HyperliquidTrading, SubmissionError};
use anyhow::{Result, bail};
use serde::Serialize;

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

impl HyperliquidTrading {
    pub(super) async fn send_default_action<T: Serialize>(
        &self,
        action: &T,
        allowed_resp: &'static str,
        err_label: &'static str,
    ) -> Result<()> {
        let prepared = self.prepare(action, "default", 0, None).await?;
        let unc = |e: reqwest::Error| SubmissionError::Uncertain(e.to_string());
        let response = prepared
            .client
            .info
            .client
            .execute(prepared.request)
            .await
            .map_err(unc)?;
        let status = response.status();
        let body = response.text().await.map_err(unc)?;
        if !status.is_success() {
            return Err(SubmissionError::Uncertain(format!("HTTP {status}")).into());
        }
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
}
