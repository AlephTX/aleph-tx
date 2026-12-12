use super::{MarketDataSupport, OrderSupport, Venue, VenueRegistry};
use anyhow::{Result, ensure};

pub(super) fn canonical_venue_id(venue_id: &str) -> &str {
    match venue_id {
        "lighter_core" | "lighter-core" => "lighter",
        "lighter_rh" | "lighter-robinhood" => "lighter_robinhood",
        "hl" => "hyperliquid",
        "tradexyz" | "trade-xyz" | "xyz" => "trade_xyz",
        "io" => "entropy",
        "bp" => "backpack",
        other => other,
    }
}

impl VenueRegistry {
    /// Register another verified HIP-3 namespace without allocating a SHM slot.
    /// Aliases resolve to the same liquidity domain as the original book.
    pub fn register_hip3(&mut self, id: &str, dex: &str) -> Result<()> {
        let valid = |s: &str| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        };
        ensure!(
            valid(id) && valid(dex) && dex != "core",
            "Invalid venue or deployer name"
        );
        ensure!(!self.0.contains_key(id), "Venue {id} is already registered");
        let liquidity_domain = format!("hyperliquid:{dex}");
        if let Some(profile) = self.lookup_onboarding_profile(id) {
            ensure!(
                profile.liquidity_domain == liquidity_domain,
                "Venue {id} already identifies another liquidity domain"
            );
        }
        self.0.insert(
            id.into(),
            Venue {
                id: id.into(),
                liquidity_domain,
                risk_domain: "hyperliquid".into(),
                hyperliquid_dex: Some(dex.into()),
                order_support: OrderSupport::RestClient,
                market_data: MarketDataSupport::LimitOrderBook,
            },
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::{VenueRegistry, lookup_venue_transport_profile};

    #[test]
    fn onboarding_and_transport_aliases_cannot_be_rebound_to_another_book() {
        let mut registry = VenueRegistry::default();
        for alias in [
            "hl",
            "io",
            "xyz",
            "bp",
            "lighter-core",
            "lighter_rh",
            "trade-xyz",
        ] {
            let transport = lookup_venue_transport_profile(alias).unwrap();
            let onboarding = registry.lookup_onboarding_profile(alias).unwrap();
            assert_eq!(onboarding.venue_id, transport.venue_id, "{alias}");
            assert!(registry.register_hip3(alias, "other").is_err(), "{alias}");
        }
        registry.register_hip3("xyz", "xyz").unwrap();
        assert_eq!(
            registry.get("xyz").unwrap().liquidity_domain,
            "hyperliquid:xyz"
        );
        assert!(registry.register_hip3("coinbase", "other").is_err());
        registry.register_hip3("custom-book", "other").unwrap();
        assert!(registry.lookup_onboarding_profile("custom-book").is_none());
        assert!(lookup_venue_transport_profile("custom-book").is_none());
    }
}
