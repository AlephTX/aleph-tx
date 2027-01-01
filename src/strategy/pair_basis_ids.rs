//! Stable, role-ordered identity for pair orders. Only the journal owns the epoch.
use super::PairBasisConfig;
use crate::runtime::venue_port::{LegRole, VenuePort};
use aleph_domain::ArcusClientOrderId;
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

/// The live pair adaptors currently all connect to mainnet. A new network must
/// be selected here together with the corresponding port constructors.
#[derive(Clone, Copy)]
pub struct OrderIdentityScope<'a> {
    network: &'a str,
    portfolio: Option<&'a str>,
}

impl<'a> OrderIdentityScope<'a> {
    pub fn portfolio(id: &'a str) -> Self {
        Self {
            network: "mainnet",
            portfolio: Some(id.trim()),
        }
    }

    pub(crate) const SINGLE_TRACK: &'static str = "track02_pair_basis";
    pub(crate) const PORTFOLIO_TRACK: &'static str = "track02_pair_basis_portfolio";

    pub(crate) fn main_track(self) -> &'static str {
        if self.portfolio.is_some() {
            Self::PORTFOLIO_TRACK
        } else {
            Self::SINGLE_TRACK
        }
    }

    pub(crate) fn single() -> Self {
        Self {
            network: "mainnet",
            portfolio: None,
        }
    }

    pub(crate) fn namespace(self, cfg: &PairBasisConfig) -> OrderNamespace {
        let mut h = Sha256::new();
        for field in [
            "pair-basis-v1",
            self.network,
            if self.portfolio.is_some() {
                "portfolio"
            } else {
                "single"
            },
            self.portfolio.unwrap_or(""),
            cfg.pair_id.trim(),
            cfg.primary.venue.as_str(),
            cfg.primary.market.trim(),
            cfg.hedge.venue.as_str(),
            cfg.hedge.market.trim(),
        ] {
            h.update((field.len() as u64).to_be_bytes());
            h.update(field.as_bytes());
        }
        let digest = h.finalize();
        let mut prefix = [0; 8];
        prefix.copy_from_slice(&digest[..8]);
        OrderNamespace(u64::from_be_bytes(prefix))
    }

    pub(crate) fn check_slots<'b>(
        self,
        slots: impl Iterator<Item = &'b PairBasisConfig>,
    ) -> Result<()> {
        let mut pairs = HashSet::new();
        let mut seen = HashSet::new();
        for cfg in slots {
            ensure!(pairs.insert(cfg.pair_id.trim()), "duplicate pair_id");
            self.namespace(cfg).register(&mut seen)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub(crate) struct OrderNamespace(u64);

#[derive(Clone, Copy)]
pub(crate) enum OrderPurpose {
    Entry,
    Hedge,
    Exit,
    PassiveExit,
    Unwind,
    Shutdown,
    Flatten,
}

impl OrderNamespace {
    /// Bind both accounts to the session even if every intent is already terminal.
    /// Keep the pair-specific venue label readable without persisting addresses.
    pub(crate) fn session_venue(self, ports: [&dyn VenuePort; 2]) -> String {
        let mut h = Sha256::new();
        h.update(b"pair-session-v1");
        h.update(self.0.to_be_bytes());
        for port in ports {
            let key = port.recovery_scope().unwrap_or_default();
            h.update((key.len() as u64).to_be_bytes());
            h.update(key.as_bytes());
        }
        format!(
            "{}_{}@v1-{}",
            ports[0].spec().venue,
            ports[1].spec().venue,
            hex::encode(h.finalize())
        )
    }

    fn register(self, seen: &mut HashSet<Self>) -> Result<()> {
        ensure!(seen.insert(self), "duplicate pair order namespace");
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn recover_leg(self, id: &str, epoch: u16, emergency: bool) -> Result<LegRole> {
        Ok(self.recover_order(id, epoch, emergency)?.0)
    }

    /// Consume only canonical IDs in the exact session that wrote the intent.
    pub(crate) fn recover_order(
        self,
        id: &str,
        epoch: u16,
        emergency: bool,
    ) -> Result<(LegRole, OrderPurpose)> {
        use OrderPurpose::*;
        ensure!(
            id.is_ascii() && id.len() == 35,
            "unverifiable legacy order identity"
        );
        let leg = match id.as_bytes()[23] {
            b'p' => LegRole::Primary,
            b'h' => LegRole::Hedge,
            _ => bail!("invalid pair order leg"),
        };
        let op = match id.as_bytes()[24] {
            b'e' => Entry,
            b'h' => Hedge,
            b'x' => Exit,
            b'p' => PassiveExit,
            b'u' => Unwind,
            b's' => Shutdown,
            b'f' => Flatten,
            _ => bail!("invalid pair order purpose"),
        };
        let seq = u64::from_str_radix(&id[25..], 16).context("invalid order sequence")?;
        ensure!(
            emergency == matches!(op, Flatten) && self.client_id(epoch, leg, op, seq)? == id,
            "order does not belong to this pair and session"
        );
        Ok((leg, op))
    }

    pub(crate) fn client_id(
        self,
        epoch: u16,
        leg: LegRole,
        purpose: OrderPurpose,
        seq: u64,
    ) -> Result<String> {
        ensure!(epoch > 0, "missing pair order epoch");
        ensure!(
            (1..=0xff_ffff_ffff).contains(&seq),
            "pair order sequence exhausted"
        );
        let leg = match leg {
            LegRole::Primary => 'p',
            LegRole::Hedge => 'h',
        };
        let (prefix, op) = match purpose {
            OrderPurpose::Entry => ("pb", 'e'),
            OrderPurpose::Hedge => ("pb", 'h'),
            OrderPurpose::Exit => ("pb", 'x'),
            OrderPurpose::PassiveExit => ("pb", 'p'),
            OrderPurpose::Unwind => ("pb", 'u'),
            OrderPurpose::Shutdown => ("pb", 's'),
            OrderPurpose::Flatten => ("pf", 'f'),
        };
        let id = format!("{prefix}-{:016x}{epoch:04x}{leg}{op}{seq:010x}", self.0);
        ArcusClientOrderId::validate_venue_ascii(&id)?;
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::pair_basis_portfolio::PairPortfolioConfig;

    #[test]
    fn role_network_and_route_are_part_of_the_namespace() {
        let cfg: PairPortfolioConfig = toml::from_str(include_str!(
            "../../config.pair_basis.multivenue_portfolio.example.toml"
        ))
        .unwrap();
        let mut pairs = cfg.expand_and_validate().unwrap();
        let route = OrderIdentityScope::portfolio(&cfg.portfolio_id);
        let first = &pairs[0].0;
        let original = route.namespace(first);
        let mut swapped = first.clone();
        std::mem::swap(&mut swapped.primary, &mut swapped.hedge);
        assert!(original != route.namespace(&swapped));
        assert!(original != OrderIdentityScope::single().namespace(first));
        assert!(original != OrderIdentityScope::portfolio("other").namespace(first));
        assert!(
            original
                != OrderIdentityScope {
                    network: "testnet",
                    ..route
                }
                .namespace(first)
        );
        pairs.reverse();
        assert!(original == route.namespace(&pairs.last().unwrap().0));
        let mut seen = HashSet::new();
        original.register(&mut seen).unwrap();
        assert!(original.register(&mut seen).is_err());
    }

    #[test]
    fn short_ids_never_truncate_or_wrap() {
        use OrderPurpose::*;
        let namespace = OrderNamespace(u64::MAX);
        let mut seen = HashSet::new();
        for op in [Entry, Hedge, Exit, PassiveExit, Unwind, Shutdown, Flatten] {
            for leg in [LegRole::Primary, LegRole::Hedge] {
                for epoch in [1, u16::MAX] {
                    for seq in [1, 0xff_ffff_ffff] {
                        let id = namespace.client_id(epoch, leg, op, seq).unwrap();
                        assert_eq!(id.len(), 35);
                        assert_eq!(id, namespace.client_id(epoch, leg, op, seq).unwrap());
                        assert!(seen.insert(id));
                    }
                }
            }
        }
        for (epoch, seq) in [(0, 1), (1, 0), (1, 1 << 40), (1, u64::MAX)] {
            assert!(
                namespace
                    .client_id(epoch, LegRole::Primary, Entry, seq)
                    .is_err()
            );
        }
        for length in [1, 36, 37] {
            assert_eq!(
                ArcusClientOrderId::validate_venue_ascii(&"a".repeat(length)).is_ok(),
                length <= 36
            );
        }
        assert!(ArcusClientOrderId::validate_venue_ascii("bad/id").is_err());
    }
}
