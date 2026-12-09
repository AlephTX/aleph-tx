//! Signed inventory attributable to this process since its verified flat start.
use crate::strategy::sequential_basis::SequentialLeg;
use rust_decimal::Decimal;

#[derive(Default)]
pub(in crate::runtime::runners) struct OwnedPositions {
    entropy: Decimal,
    lighter: Decimal,
}

impl OwnedPositions {
    pub(in crate::runtime::runners) fn record(
        &mut self,
        leg: SequentialLeg,
        buy: bool,
        filled: Decimal,
    ) {
        let pos = match leg {
            SequentialLeg::Entropy => &mut self.entropy,
            SequentialLeg::Lighter => &mut self.lighter,
        };
        *pos += if buy { filled } else { -filled };
    }

    pub(in crate::runtime::runners) fn net(&self, leg: SequentialLeg) -> Decimal {
        match leg {
            SequentialLeg::Entropy => self.entropy,
            SequentialLeg::Lighter => self.lighter,
        }
    }

    pub(in crate::runtime::runners) fn reducible(
        &self,
        leg: SequentialLeg,
        account_net: Decimal,
    ) -> Decimal {
        let owned = self.net(leg);
        if account_net > Decimal::ZERO {
            owned.max(Decimal::ZERO).min(account_net)
        } else {
            owned.min(Decimal::ZERO).max(account_net)
        }
    }

    /// Compare owned inventory with a venue snapshot within per-leg step tolerances, so
    /// sub-step dust that the flat-start preflight accepted does not halt the first refresh.
    pub(in crate::runtime::runners) fn matches_account(
        &self,
        entropy: Decimal,
        lighter: Decimal,
        e_tol: Decimal,
        l_tol: Decimal,
    ) -> bool {
        (self.entropy - entropy).abs() <= e_tol.abs()
            && (self.lighter - lighter).abs() <= l_tol.abs()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_snapshots_do_not_grant_ownership_or_permit_opposite_side_reductions() {
        let mut positions = OwnedPositions::default();
        let (e, l) = (SequentialLeg::Entropy, SequentialLeg::Lighter);
        for qty in [Decimal::ONE, -Decimal::ONE] {
            assert_eq!(positions.reducible(e, qty), Decimal::ZERO);
        }
        positions.record(e, true, Decimal::new(4, 1));
        positions.record(l, false, Decimal::new(3, 1));
        let zero = Decimal::ZERO;
        assert!(!positions.matches_account(Decimal::ONE, -Decimal::ONE, zero, zero));
        assert!(positions.matches_account(Decimal::new(4, 1), -Decimal::new(3, 1), zero, zero));
        assert_eq!(positions.reducible(e, Decimal::ONE), Decimal::new(4, 1));
        assert_eq!(
            positions.reducible(e, Decimal::new(2, 1)),
            Decimal::new(2, 1)
        );
        assert_eq!(positions.reducible(e, -Decimal::ONE), Decimal::ZERO);
        assert_eq!(positions.reducible(l, -Decimal::ONE), -Decimal::new(3, 1));
        assert_eq!(positions.reducible(l, Decimal::ONE), Decimal::ZERO);
    }

    #[test]
    fn sub_step_dust_matches_within_tolerance_but_a_full_step_does_not() {
        let positions = OwnedPositions::default();
        let tol = Decimal::new(5, 3);
        assert!(positions.matches_account(Decimal::new(4, 3), -Decimal::new(5, 3), tol, tol));
        assert!(!positions.matches_account(Decimal::new(1, 2), Decimal::ZERO, tol, tol));
        assert!(!positions.matches_account(Decimal::ZERO, -Decimal::new(1, 2), tol, tol));
    }
}
