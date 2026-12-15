//! Configuration schema for single-process multi-symbol `Arcus <-> TradeXYZ` portfolio mode.

use crate::strategy::arcus_xyz_basis::ArcusXyzBasisConfig;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::Path;

/// One tradeable `(Arcus, Hyperliquid HIP-3)` symbol slot inside a shared-account portfolio.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PortfolioSymbolSpec {
    pub arcus_symbol: String,
    pub hl_coin: String,
    pub shm_symbol_id: usize,
    #[serde(default)]
    pub entry_bp: Option<f64>,
    #[serde(default)]
    pub exit_bp: Option<f64>,
    #[serde(default)]
    pub clip_usd: Option<f64>,
    #[serde(default)]
    pub max_notional_usd: Option<f64>,
}

/// Multi-symbol portfolio configuration sharing one Arcus/Hyperliquid account, one HL WS
/// execution session, one `clearinghouseState` refresh loop, and one daily loss guard.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ArcusXyzPortfolioConfig {
    /// Shared gross notional cap across ALL symbol slots combined (USD).
    pub portfolio_max_notional_usd: f64,
    /// Shared base profile (network, hl_dex, fees, recovery, order budget, tail risk, journal,
    /// daily loss state, and SHM paths).
    pub base: ArcusXyzBasisConfig,
    /// Ordered list of symbol slots scanned every `base.poll_interval_ms`.
    pub symbols: Vec<PortfolioSymbolSpec>,
}

impl ArcusXyzPortfolioConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read portfolio config {}", path.display()))?;
        let cfg: Self = toml::from_str(&raw)
            .with_context(|| format!("failed to parse portfolio config {}", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Materialize the per-symbol [`ArcusXyzBasisConfig`] for a given slot.
    #[must_use]
    pub fn symbol_config(&self, spec: &PortfolioSymbolSpec) -> ArcusXyzBasisConfig {
        let mut cfg = self.base.clone();
        cfg.arcus_symbol = spec.arcus_symbol.clone();
        cfg.hl_coin = spec.hl_coin.clone();
        cfg.shm_book_feed.symbol_id = spec.shm_symbol_id;
        if let Some(v) = spec.entry_bp {
            cfg.entry_bp = v;
        }
        if let Some(v) = spec.exit_bp {
            cfg.exit_bp = v;
        }
        if let Some(v) = spec.clip_usd {
            cfg.clip_usd = v;
        }
        if let Some(v) = spec.max_notional_usd {
            cfg.max_notional_usd = v;
        }
        cfg
    }

    /// Canonical sorted symbol tag list for scope binding and checkpoint validation.
    #[must_use]
    pub fn sorted_scope_key(&self) -> String {
        let mut pairs: Vec<String> = self
            .symbols
            .iter()
            .map(|s| format!("{}={}", s.arcus_symbol, s.hl_coin))
            .collect();
        pairs.sort();
        pairs.join(",")
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.symbols.is_empty(),
            "portfolio config must declare at least 1 symbol slot"
        );
        ensure!(
            self.portfolio_max_notional_usd.is_finite() && self.portfolio_max_notional_usd > 0.0,
            "portfolio_max_notional_usd must be finite and > 0"
        );
        let mut seen_arc = HashSet::new();
        let mut seen_hl = HashSet::new();
        let mut seen_sid = HashSet::new();
        for spec in &self.symbols {
            ensure!(
                seen_arc.insert(spec.arcus_symbol.to_ascii_uppercase()),
                "duplicate portfolio arcus_symbol '{}'",
                spec.arcus_symbol
            );
            ensure!(
                seen_hl.insert(spec.hl_coin.clone()),
                "duplicate portfolio hl_coin '{}'",
                spec.hl_coin
            );
            ensure!(
                seen_sid.insert(spec.shm_symbol_id),
                "duplicate portfolio shm_symbol_id {}",
                spec.shm_symbol_id
            );
            let sym_cfg = self.symbol_config(spec);
            sym_cfg.validate().with_context(|| {
                format!(
                    "invalid portfolio slot {}/{}",
                    spec.arcus_symbol, spec.hl_coin
                )
            })?;
            ensure!(
                self.portfolio_max_notional_usd >= sym_cfg.clip_usd,
                "portfolio_max_notional_usd ({}) must be >= slot {} clip_usd ({})",
                self.portfolio_max_notional_usd,
                spec.arcus_symbol,
                sym_cfg.clip_usd
            );
        }
        Ok(())
    }

    pub fn validate_canary_caps(&self) -> Result<()> {
        self.validate()?;
        ensure!(
            self.portfolio_max_notional_usd <= self.base.canary_max_total_notional_usd + 1e-9,
            "portfolio_max_notional_usd ({}) exceeds base.canary_max_total_notional_usd ({})",
            self.portfolio_max_notional_usd,
            self.base.canary_max_total_notional_usd
        );
        for spec in &self.symbols {
            self.symbol_config(spec)
                .validate_canary_caps()
                .with_context(|| {
                    format!(
                        "invalid canary caps on portfolio slot {}/{}",
                        spec.arcus_symbol, spec.hl_coin
                    )
                })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::runners::arcus_xyz::tests::example_cfg;

    #[test]
    fn portfolio_config_validates_unique_slots_and_overrides() {
        let mut base = example_cfg();
        base.hl_dex = "xyz".into();
        base.hl_coin = "xyz:MU".into();
        base.arcus_symbol = "MU-USD".into();
        let cfg = ArcusXyzPortfolioConfig {
            portfolio_max_notional_usd: 60.0,
            base,
            symbols: vec![
                PortfolioSymbolSpec {
                    arcus_symbol: "MU-USD".into(),
                    hl_coin: "xyz:MU".into(),
                    shm_symbol_id: 1006,
                    entry_bp: Some(10.0),
                    exit_bp: Some(2.0),
                    clip_usd: Some(20.0),
                    max_notional_usd: Some(40.0),
                },
                PortfolioSymbolSpec {
                    arcus_symbol: "META-USD".into(),
                    hl_coin: "xyz:META".into(),
                    shm_symbol_id: 1009,
                    entry_bp: Some(11.0),
                    exit_bp: Some(2.0),
                    clip_usd: Some(20.0),
                    max_notional_usd: Some(40.0),
                },
            ],
        };
        cfg.validate().unwrap();
        let meta = cfg.symbol_config(&cfg.symbols[1]);
        assert_eq!(meta.arcus_symbol, "META-USD");
        assert_eq!(meta.hl_coin, "xyz:META");
        assert_eq!(meta.shm_book_feed.symbol_id, 1009);
        assert!((meta.entry_bp - 11.0).abs() < 1e-12);

        let mut dup = cfg.clone();
        dup.symbols[1].shm_symbol_id = 1006;
        assert!(dup.validate().is_err());

        // Lock-free SHM mode permits 10 ms (100 Hz) scanning while REST-only keeps >= 50 ms floor.
        let mut fast_shm = cfg.clone();
        fast_shm.base.shm_book_feed.enabled = true;
        fast_shm.base.poll_interval_ms = 10;
        fast_shm.validate().unwrap();
        fast_shm.base.poll_interval_ms = 5;
        assert!(fast_shm.validate().is_err());
        let mut fast_rest = cfg;
        fast_rest.base.shm_book_feed.enabled = false;
        fast_rest.base.poll_interval_ms = 10;
        assert!(fast_rest.validate().is_err());
    }

    #[test]
    fn portfolio_cli_commands_parse_and_require_live_confirmation() {
        use crate::runtime::runners::arcus_xyz::{Command, parse_command};
        let to_args = |xs: &[&str]| xs.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert!(matches!(
            parse_command(&to_args(&["--portfolio-check", "p.toml"])).unwrap(),
            Command::PortfolioCheck { .. }
        ));
        assert!(matches!(
            parse_command(&to_args(&[
                "--portfolio-preflight",
                "p.toml",
                "--env",
                "e.env"
            ]))
            .unwrap(),
            Command::PortfolioPreflight { .. }
        ));
        assert!(
            parse_command(&to_args(&[
                "--portfolio-canary",
                "p.toml",
                "--env",
                "e.env"
            ]))
            .is_err()
        );
        assert!(matches!(
            parse_command(&to_args(&[
                "--portfolio-canary",
                "p.toml",
                "--env",
                "e.env",
                "--confirm-live-canary"
            ]))
            .unwrap(),
            Command::PortfolioCanary { .. }
        ));
    }
}
