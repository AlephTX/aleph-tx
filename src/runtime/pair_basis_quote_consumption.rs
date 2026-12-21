//! Snapshot the ports selected at startup. Reading this manifest never probes a book.
use super::super::shm_config;
use super::{PairBasisConfig, SessionInfo, VenuePort};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

#[derive(Serialize)]
pub(super) struct PortfolioSession {
    #[serde(flatten)]
    session: SessionInfo,
    quote_consumption: Consumption,
}

#[derive(Serialize)]
struct Consumption {
    version: u8,
    invocation: Option<String>,
    legs: usize,
    rest_legs: usize,
    invalid_legs: usize,
    markets: Vec<Market>,
}

#[derive(Serialize)]
struct Market {
    source: String,
    exchange_id: u8,
    symbol_id: usize,
    connected: usize,
    unavailable: usize,
}

impl PortfolioSession {
    pub(super) fn new<P: VenuePort, H: VenuePort>(
        session: SessionInfo,
        slots: &[(PairBasisConfig, P, H)],
    ) -> Self {
        let invocation = std::env::var("INVOCATION_ID").ok();
        Self {
            session,
            quote_consumption: Consumption::capture(slots, invocation.as_deref()),
        }
    }

    pub(super) fn session_id(&self) -> &str {
        &self.session.session_id
    }
}

impl Consumption {
    fn capture<P: VenuePort, H: VenuePort>(
        slots: &[(PairBasisConfig, P, H)],
        invocation: Option<&str>,
    ) -> Self {
        let mut markets = BTreeMap::new();
        let mut rest_legs = 0;
        let mut invalid_legs = 0;
        for (cfg, p, h) in slots {
            let Some(shm) = shm_config(cfg) else {
                if cfg.shm_bbo_path.is_none() && cfg.shm_depth_path.is_none() {
                    rest_legs += 2;
                } else {
                    invalid_legs += 2;
                }
                continue;
            };
            // Match the monitor's source without emitting either path. SHM paths cannot contain NUL.
            let source = Sha256::new()
                .chain_update(shm.bbo_shm_path.as_bytes())
                .chain_update([0])
                .chain_update(shm.depth_shm_path.as_bytes())
                .finalize();
            for (exchange_id, connected) in [
                (shm.primary_exchange_id, p.has_fast_book_feed()),
                (shm.hedge_exchange_id, h.has_fast_book_feed()),
            ] {
                let market = markets
                    .entry((source, exchange_id, shm.symbol_id))
                    .or_insert_with(|| Market {
                        source: hex::encode(source),
                        exchange_id,
                        symbol_id: shm.symbol_id,
                        connected: 0,
                        unavailable: 0,
                    });
                if connected {
                    market.connected += 1;
                } else {
                    market.unavailable += 1;
                }
            }
        }
        Self {
            version: 1,
            invocation: invocation
                .filter(|v| {
                    v.len() == 32
                        && v.bytes().all(|b| b.is_ascii_hexdigit())
                        && v.bytes().any(|b| b != b'0')
                })
                .map(|v| hex::encode(Sha256::digest(v.to_ascii_lowercase()))),
            legs: slots.len() * 2,
            rest_legs,
            invalid_legs,
            markets: markets.into_values().collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::pair_basis_portfolio::PairPortfolioConfig;
    use crate::runtime::venue_port::adapters::SimVenuePort;

    fn config() -> PairBasisConfig {
        let cfg: PairPortfolioConfig = toml::from_str(include_str!(
            "../../config.pair_basis.multivenue_portfolio.example.toml"
        ))
        .unwrap();
        cfg.expand_and_validate().unwrap().remove(0).0
    }

    fn slot(
        cfg: PairBasisConfig,
        p: bool,
        h: bool,
    ) -> (PairBasisConfig, SimVenuePort, SimVenuePort) {
        let primary = SimVenuePort::new(cfg.primary.clone(), 100.0).unwrap();
        let hedge = SimVenuePort::new(cfg.hedge.clone(), 100.0).unwrap();
        primary.set_fast_book_max_age_ms(p.then_some(5_000));
        hedge.set_fast_book_max_age_ms(h.then_some(5_000));
        (cfg, primary, hedge)
    }

    #[test]
    fn manifest_deduplicates_effective_keys_and_counts_each_leg() {
        let mut cfg = config();
        cfg.primary.shm_symbol_id = None;
        cfg.hedge.shm_symbol_id = Some(123);
        cfg.primary.shm_exchange_id = Some(7);
        let mut slots: Vec<_> = (0..38).map(|i| slot(cfg.clone(), i > 0, true)).collect();
        let manifest = Consumption::capture(&slots, Some("1234567890abcdef1234567890abcdef"));
        assert_eq!(manifest.legs, 76);
        assert_eq!(manifest.markets.len(), 2);
        let m = &manifest.markets[0];
        assert_eq!(
            (m.exchange_id, m.symbol_id, m.connected, m.unavailable),
            (7, 123, 37, 1)
        );
        assert_eq!(
            (
                manifest.markets[1].exchange_id,
                manifest.markets[1].connected
            ),
            (9, 38)
        );
        assert_eq!(
            m.source,
            "46aea8cc4333f16e61cfcda9170aa403ef93be7e657839278693a61e112cb86f"
        );
        assert_eq!(
            manifest.invocation.as_deref(),
            Some("cc75443d8979fe5cdbdf2de55b822ec8b63bc55348c2e451b46b19f4746885ca")
        );
        assert!(
            Consumption::capture(&slots, Some("00000000000000000000000000000000"))
                .invocation
                .is_none()
        );
        slots.reverse();
        let reversed = Consumption::capture(&slots, Some("1234567890abcdef1234567890abcdef"));
        assert_eq!(
            serde_json::to_value(manifest).unwrap(),
            serde_json::to_value(reversed).unwrap()
        );
    }

    #[test]
    fn manifest_distinguishes_rest_partial_config_failed_and_distinct_sources() {
        let mut cfg = config();
        cfg.primary.shm_symbol_id = Some(456);
        cfg.hedge.shm_symbol_id = Some(123);
        let mut slots = vec![slot(cfg.clone(), true, true)];
        cfg.shm_bbo_path = Some("/synthetic/alternate".to_owned());
        slots.push(slot(cfg.clone(), false, false));
        cfg.shm_depth_path = None;
        slots.push(slot(cfg.clone(), false, false));
        cfg.shm_bbo_path = None;
        slots.push(slot(cfg, false, false));
        let session = SessionInfo {
            session_id: "test".into(),
            network: "test".into(),
            exchange: "pair_basis_portfolio".into(),
            symbol: "portfolio".into(),
            market_id: 0,
            account: 0,
            hedge_account: None,
        };
        let value = serde_json::to_value(PortfolioSession::new(session, &slots)).unwrap();
        assert_eq!(value["session_id"], "test");
        let manifest = &value["quote_consumption"];
        assert_eq!(manifest["version"], 1);
        assert_eq!(manifest["legs"], 8);
        assert_eq!(manifest["rest_legs"], 2);
        assert_eq!(manifest["invalid_legs"], 2);
        let rows = manifest["markets"].as_array().unwrap();
        assert_eq!(rows.len(), 4);
        assert!(rows.iter().all(|m| m["symbol_id"] == 456));
        assert_ne!(rows[0]["source"], rows[2]["source"]);
        assert_eq!(rows.iter().filter(|m| m["unavailable"] == 1).count(), 2);
        assert!(!value.to_string().contains("/synthetic/"));
    }
}
