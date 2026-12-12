use super::{
    MarketDataSupport, OrderSupport, Venue, VenueOnboardingProfile, VenueRegistry,
    VenueTransportProfile,
};
use anyhow::{Result, ensure};
use std::borrow::Cow;

pub(super) fn canonical_venue_id(venue_id: &str) -> Cow<'_, str> {
    let trimmed = venue_id.trim();
    let norm: Cow<'_, str> = if trimmed.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(trimmed.to_ascii_lowercase())
    } else {
        Cow::Borrowed(trimmed)
    };
    match norm.as_ref() {
        "lighter_core" | "lighter-core" => Cow::Borrowed("lighter"),
        "lighter_rh" | "lighter-rh" | "lighter-robinhood" => Cow::Borrowed("lighter_robinhood"),
        "hl" => Cow::Borrowed("hyperliquid"),
        "tradexyz" | "trade-xyz" | "xyz" => Cow::Borrowed("trade_xyz"),
        "io" => Cow::Borrowed("entropy"),
        "bp" => Cow::Borrowed("backpack"),
        _ => norm,
    }
}

fn check_hip3_profile_conflict(
    id: &str,
    liquidity_domain: &str,
    onboarding: Option<&VenueOnboardingProfile>,
    transport: Option<&VenueTransportProfile>,
) -> Result<()> {
    if let Some(profile) = onboarding {
        ensure!(
            profile.liquidity_domain == liquidity_domain,
            "Venue {id} already identifies another liquidity domain"
        );
    } else {
        ensure!(
            transport.is_none(),
            "Venue {id} already identifies a transport profile"
        );
    }
    Ok(())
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
        let onboarding = self.lookup_onboarding_profile(id);
        let transport = super::lookup_venue_transport_profile(id);
        check_hip3_profile_conflict(
            id,
            &liquidity_domain,
            onboarding.as_ref(),
            transport.as_ref(),
        )?;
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
    use super::check_hip3_profile_conflict;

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
            "lighter-rh",
            "lighter-robinhood",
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

    #[test]
    fn canonical_venue_id_normalizes_case_and_whitespace_for_profile_lookups() {
        let registry = VenueRegistry::default();
        for (raw, expected) in [
            ("Lighter", "lighter"),
            (" XYZ ", "trade_xyz"),
            ("HL", "hyperliquid"),
            ("lighter-rh", "lighter_robinhood"),
            (" LIGHTER-RH ", "lighter_robinhood"),
            (" IO ", "entropy"),
            (" BP ", "backpack"),
        ] {
            let onboarding = registry
                .lookup_onboarding_profile(raw)
                .unwrap_or_else(|| panic!("missing onboarding profile for {raw:?}"));
            let transport = lookup_venue_transport_profile(raw)
                .unwrap_or_else(|| panic!("missing transport profile for {raw:?}"));
            assert_eq!(onboarding.venue_id, expected, "{raw:?}");
            assert_eq!(transport.venue_id, expected, "{raw:?}");
        }
    }

    #[test]
    fn transport_only_profile_alias_cannot_be_rebound_to_foreign_hip3_domain() {
        let transport = lookup_venue_transport_profile("lighter-rh").unwrap();
        assert!(
            check_hip3_profile_conflict(
                "transport-only",
                "hyperliquid:other",
                None,
                Some(&transport)
            )
            .is_err()
        );
        assert!(
            check_hip3_profile_conflict("custom-book", "hyperliquid:other", None, None).is_ok()
        );
    }
}
