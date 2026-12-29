//! Diagnostic only. No result here can enter the order or clean-proof paths.
use super::*;
use rust_decimal::Decimal;

const UNKNOWN: &str = "arcus_fenced_pair_unknown";
const CHANGED: &str = "arcus_fenced_pair_changed";
const MATCHED: &str = "arcus_fenced_pair_unchanged";
const IMBALANCED: &str = "arcus_fenced_pair_imbalanced";

fn quantity(
    listing: &anyhow::Result<usize>,
    account: &anyhow::Result<VenueAccountState>,
    from: u64,
    through: u64,
) -> Option<Decimal> {
    let st = account.as_ref().ok()?;
    (matches!(listing, Ok(0))
        && st.is_authoritative
        && st.open_orders_count == 0
        && from != 0
        && (from..=through).contains(&st.observed_at_ms))
    .then_some(st.position_qty)
}

fn compare(initial: (Decimal, Decimal), observed: (Decimal, Decimal)) -> &'static str {
    if observed != initial {
        CHANGED
    } else if observed.0.is_zero() && observed.1.is_zero() {
        // Zero on an omitted market never certifies flatness.
        UNKNOWN
    } else if observed.0 == -observed.1 {
        MATCHED
    } else {
        IMBALANCED
    }
}

pub(super) fn classify<P: VenuePort, H: VenuePort>(
    coord: &PairBasisCoordinator<P, H>,
    listings: &LegResults<usize>,
    initial: &LegResults<VenueAccountState>,
    initial_ms: u64,
    hedge: (
        &Option<anyhow::Result<usize>>,
        &Option<anyhow::Result<VenueAccountState>>,
    ),
    w: ShutdownObservationWindow,
    until: Instant,
) -> &'static str {
    let observation = || {
        if !coord.shutdown_has_undispatched_journal()
            || coord.primary_port().spec().venue != VenueKind::Arcus
            || !coord.hedge_port().spec().venue.is_hyperliquid_family()
            || w.list_fence >= w.account_fence
            || w.list_start_ms > w.account_start_ms
            || ShutdownBudget::mono_now() >= until
        {
            return None;
        }
        let initial = (
            quantity(&listings.0, &initial.0, initial_ms, w.list_start_ms)?,
            quantity(&listings.1, &initial.1, initial_ms, w.list_start_ms)?,
        );
        let h = quantity(
            hedge.0.as_ref()?,
            hedge.1.as_ref()?,
            w.account_start_ms,
            w.end_ms,
        )?;
        let p = coord.primary_port().shutdown_observed_position(w)?;
        (ShutdownBudget::mono_now() < until).then(|| compare(initial, (p, h)))
    };
    observation().unwrap_or(UNKNOWN)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shutdown_observation_distinguishes_shape_from_proof() {
        let q = Decimal::ONE;
        let z = Decimal::ZERO;
        assert_eq!(compare((q, -q), (q, -q)), MATCHED);
        assert_eq!(compare((q, -q), (-q, q)), CHANGED);
        assert_eq!(compare((q, -q), (z, -q)), CHANGED);
        assert_eq!(compare((q, -q), (z, z)), CHANGED);
        assert_eq!(compare((q, z), (q, z)), IMBALANCED);
        assert_eq!(compare((q, q), (q, q)), IMBALANCED);
        assert_eq!(compare((z, z), (z, z)), UNKNOWN);
    }

    #[test]
    fn shutdown_observation_rejects_stale_or_nonempty_hedge() {
        let st = VenueAccountState {
            equity_usd: 1.,
            available_margin_usd: 1.,
            position_qty: Decimal::ONE,
            open_orders_count: 0,
            observed_at_ms: 11,
            is_authoritative: true,
        };
        let test = |listing, account| quantity(&listing, &account, 10, 11);
        assert_eq!(test(Ok(0), Ok(st)), Some(Decimal::ONE));
        assert_eq!(test(Ok(1), Ok(st)), None);
        assert_eq!(test(Err(anyhow::anyhow!("listing")), Ok(st)), None);
        assert_eq!(test(Ok(0), Err(anyhow::anyhow!("account"))), None);
        for bad in [
            VenueAccountState {
                observed_at_ms: 9,
                ..st
            },
            VenueAccountState {
                observed_at_ms: 12,
                ..st
            },
            VenueAccountState {
                is_authoritative: false,
                ..st
            },
            VenueAccountState {
                open_orders_count: 1,
                ..st
            },
        ] {
            assert_eq!(test(Ok(0), Ok(bad)), None);
        }
    }
}
