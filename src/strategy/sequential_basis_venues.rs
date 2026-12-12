use super::{EntropyLighterConfig, SequentialBasisEngine, SequentialLeg};
use aleph_domain::VenueId;
use anyhow::{Result, bail};

impl EntropyLighterConfig {
    pub(super) fn primary_venue(&self) -> Result<(VenueId, &'static str)> {
        match self.hl_dex.as_str() {
            "io" => Ok((VenueId::ENTROPY, "entropy")),
            "xyz" => Ok((VenueId::TRADE_XYZ, "trade_xyz")),
            "arcus" => Ok((VenueId::ARCUS, "arcus")),
            dex => bail!("bad hl_dex '{dex}'"),
        }
    }
}

impl SequentialBasisEngine {
    pub(crate) fn venue_name_for(&self, leg: SequentialLeg) -> &str {
        let cfg = self.core.config();
        match leg {
            SequentialLeg::Entropy => &cfg.primary_venue_id,
            SequentialLeg::Lighter => &cfg.hedge_venue_id,
        }
    }

    /// Resolve an execution role to the venue of this configured market.
    pub fn venue_id_for(&self, leg: SequentialLeg) -> VenueId {
        match leg {
            SequentialLeg::Entropy => self.primary_venue_id,
            SequentialLeg::Lighter => VenueId::LIGHTER_CORE,
        }
    }
}

impl SequentialLeg {
    /// Venue on the original Entropy × Lighter route. Multi-route callers use
    /// [`SequentialBasisEngine::venue_id_for`] with their configured engine.
    pub const fn venue_id(self) -> VenueId {
        match self {
            Self::Entropy => VenueId::ENTROPY,
            Self::Lighter => VenueId::LIGHTER_CORE,
        }
    }
}
