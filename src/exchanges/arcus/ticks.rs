//! Canonical Arcus price-tick validation and conservative tiered quantization.
//!
//! Shared across [`super::ArcusSigner`], [`crate::runtime::venue_port::live::ArcusLivePort`],
//! and [`crate::strategy::arcus_xyz_basis::quantize_arcus_limit_price`] so every locally
//! quantized Arcus price is guaranteed to satisfy [`validate_price_tick`], including when
//! rounding crosses a price-band tier boundary.

use super::{TickTier, units};
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::{Decimal, RoundingStrategy};

fn gcd_u128(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

fn lcm_decimal(a: Decimal, b: Decimal) -> Result<Decimal> {
    ensure!(
        a > Decimal::ZERO && b > Decimal::ZERO,
        "Arcus tick size must be positive"
    );
    let a_norm = a.normalize();
    let b_norm = b.normalize();
    if b_norm.checked_rem(a_norm) == Some(Decimal::ZERO) {
        return Ok(b_norm);
    }
    if a_norm.checked_rem(b_norm) == Some(Decimal::ZERO) {
        return Ok(a_norm);
    }
    let scale = a_norm.scale().max(b_norm.scale());
    ensure!(scale <= 12, "Arcus tick scale exceeds 12 decimal places");
    let pow10 = 10_i128.checked_pow(scale).context("Arcus tick overflow")?;
    let pow10_dec = Decimal::from_i128_with_scale(pow10, 0);
    let a_scaled = (a_norm * pow10_dec).normalize();
    let b_scaled = (b_norm * pow10_dec).normalize();
    ensure!(
        a_scaled.fract().is_zero()
            && b_scaled.fract().is_zero()
            && a_scaled > Decimal::ZERO
            && b_scaled > Decimal::ZERO,
        "Arcus tick sizes cannot be represented cleanly at scale {scale}"
    );
    let a_u = u128::try_from(a_scaled.mantissa()).context("Arcus tick overflow")?;
    let b_u = u128::try_from(b_scaled.mantissa()).context("Arcus tick overflow")?;
    let g = gcd_u128(a_u, b_u);
    let lcm_u = (a_u / g)
        .checked_mul(b_u)
        .context("Arcus tick LCM overflow")?;
    let lcm_i = i128::try_from(lcm_u).context("Arcus tick LCM exceeds Decimal range")?;
    Ok(Decimal::from_i128_with_scale(lcm_i, scale).normalize())
}

/// Validate base tick and optional ascending price-band tiers for an Arcus market.
pub fn validate_tick_rules(tick_size: Decimal, tick_tiers: &[TickTier]) -> Result<()> {
    ensure!(
        tick_size > Decimal::ZERO,
        "Arcus tick size must be positive"
    );
    let mut last = Decimal::ZERO;
    let mut unbounded = false;
    for tier in tick_tiers {
        ensure!(
            !unbounded && tier.tick > Decimal::ZERO,
            "Invalid Arcus tick ladder"
        );
        if let Some(upper) = tier.up_to_price {
            ensure!(upper > last, "Invalid Arcus tick ladder");
            last = upper;
        } else {
            unbounded = true;
        }
    }
    Ok(())
}

/// Validate a price against Arcus base tick and any matching price-band tier.
pub fn validate_price_tick(
    price: Decimal,
    tick_size: Decimal,
    tick_tiers: &[TickTier],
) -> Result<u64> {
    let base_units = units(price, tick_size)?;
    let mut last = Decimal::ZERO;
    for tier in tick_tiers {
        ensure!(
            tier.up_to_price.is_none_or(|upper| upper > last),
            "Invalid Arcus tick ladder"
        );
        if tier.up_to_price.is_none_or(|upper| price <= upper) {
            units(price, tier.tick)?;
            return Ok(base_units);
        }
        last = tier.up_to_price.context("Invalid Arcus tick ladder")?;
    }
    ensure!(tick_tiers.is_empty(), "Price outside Arcus tick ladder");
    Ok(base_units)
}

fn active_tier_index(price: Decimal, tick_tiers: &[TickTier]) -> Result<Option<usize>> {
    if tick_tiers.is_empty() {
        return Ok(None);
    }
    for (idx, tier) in tick_tiers.iter().enumerate() {
        if tier.up_to_price.is_none_or(|upper| price <= upper) {
            return Ok(Some(idx));
        }
    }
    bail!("Price outside Arcus tick ladder")
}

/// Return the effective price tick (LCM of base `tick_size` and active band tier) at `price`.
pub fn effective_tick_size_at(
    price: Decimal,
    tick_size: Decimal,
    tick_tiers: &[TickTier],
) -> Result<Decimal> {
    ensure!(price > Decimal::ZERO, "price must be positive");
    validate_tick_rules(tick_size, tick_tiers)?;
    match active_tier_index(price, tick_tiers)? {
        Some(idx) => lcm_decimal(tick_size, tick_tiers[idx].tick),
        None => Ok(tick_size.normalize()),
    }
}

/// Conservatively align a limit price onto the Arcus base + tiered tick grid (`<= raw_price` for
/// buys, `>= raw_price` for sells), converging cleanly across tier boundaries so every `Ok(px)`
/// passes [`validate_price_tick`].
pub fn quantize_price_for_ticks(
    raw_price: Decimal,
    tick_size: Decimal,
    tick_tiers: &[TickTier],
    is_buy: bool,
) -> Result<Decimal> {
    ensure!(raw_price > Decimal::ZERO, "price must be positive");
    validate_tick_rules(tick_size, tick_tiers)?;
    let strategy = if is_buy {
        RoundingStrategy::ToNegativeInfinity
    } else {
        RoundingStrategy::ToPositiveInfinity
    };
    if tick_tiers.is_empty() {
        let tick = tick_size.normalize();
        let ticks = (raw_price / tick).round_dp_with_strategy(0, strategy);
        ensure!(ticks > Decimal::ZERO, "quantized Arcus price non-positive");
        let px = (ticks * tick).normalize();
        validate_price_tick(px, tick_size, tick_tiers)?;
        return Ok(px);
    }

    let mut tier_idx = active_tier_index(raw_price, tick_tiers)?
        .expect("non-empty tick_tiers matched active tier");
    let mut candidate = raw_price;
    for _ in 0..=tick_tiers.len() {
        let eff_tick = lcm_decimal(tick_size, tick_tiers[tier_idx].tick)?;
        if is_buy {
            let ticks = (candidate / eff_tick).round_dp_with_strategy(0, strategy);
            let next = (ticks * eff_tick).normalize();
            // Check lower-tier step-down BEFORE rejecting ticks == 0 so valid buy prices below a
            // coarse tier's first grid point step down cleanly into the lower tier.
            if tier_idx > 0 {
                let prev_upper = tick_tiers[tier_idx - 1]
                    .up_to_price
                    .context("Invalid Arcus tick ladder")?;
                if next <= prev_upper {
                    tier_idx -= 1;
                    candidate = prev_upper;
                    continue;
                }
            }
            ensure!(ticks > Decimal::ZERO, "quantized Arcus price non-positive");
            validate_price_tick(next, tick_size, tick_tiers)?;
            return Ok(next);
        }

        let mut ticks = (candidate / eff_tick).round_dp_with_strategy(0, strategy);
        let mut next = (ticks * eff_tick).normalize();
        if tier_idx > 0 {
            let prev_upper = tick_tiers[tier_idx - 1]
                .up_to_price
                .context("Invalid Arcus tick ladder")?;
            if next <= prev_upper {
                ticks = (prev_upper / eff_tick)
                    .round_dp_with_strategy(0, RoundingStrategy::ToNegativeInfinity)
                    + Decimal::ONE;
                next = (ticks * eff_tick).normalize();
            }
        }
        if let Some(upper) = tick_tiers[tier_idx].up_to_price
            && next > upper
        {
            tier_idx += 1;
            ensure!(
                tier_idx < tick_tiers.len(),
                "Price outside Arcus tick ladder"
            );
            candidate = upper;
            continue;
        }
        ensure!(ticks > Decimal::ZERO, "quantized Arcus price non-positive");
        validate_price_tick(next, tick_size, tick_tiers)?;
        return Ok(next);
    }
    bail!("Arcus tiered price quantization did not converge")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn d(s: &str) -> Decimal {
        Decimal::from_str(s).unwrap()
    }

    #[test]
    fn tiered_quantization_handles_boundary_crossings_empty_bands_and_lcm() {
        let tiers_std = vec![
            TickTier {
                up_to_price: Some(d("100")),
                tick: d("0.01"),
            },
            TickTier {
                up_to_price: None,
                tick: d("0.1"),
            },
        ];
        assert_eq!(
            quantize_price_for_ticks(d("100.05"), d("0.01"), &tiers_std, true).unwrap(),
            d("100")
        );
        assert_eq!(
            quantize_price_for_ticks(d("99.995"), d("0.01"), &tiers_std, false).unwrap(),
            d("100")
        );

        let tiers_non_div = vec![
            TickTier {
                up_to_price: Some(d("100.05")),
                tick: d("0.03"),
            },
            TickTier {
                up_to_price: None,
                tick: d("0.1"),
            },
        ];
        assert_eq!(
            quantize_price_for_ticks(d("100.06"), d("0.01"), &tiers_non_div, true).unwrap(),
            d("100.05")
        );
        assert_eq!(
            quantize_price_for_ticks(d("100.04"), d("0.01"), &tiers_non_div, false).unwrap(),
            d("100.05")
        );
        assert_eq!(
            quantize_price_for_ticks(d("100.051"), d("0.01"), &tiers_non_div, false).unwrap(),
            d("100.1")
        );

        let tiers_empty_mid = vec![
            TickTier {
                up_to_price: Some(d("100")),
                tick: d("0.01"),
            },
            TickTier {
                up_to_price: Some(d("100.05")),
                tick: d("0.1"),
            },
            TickTier {
                up_to_price: None,
                tick: d("0.1"),
            },
        ];
        assert_eq!(
            quantize_price_for_ticks(d("100.04"), d("0.01"), &tiers_empty_mid, true).unwrap(),
            d("100")
        );
        assert_eq!(
            quantize_price_for_ticks(d("100.04"), d("0.01"), &tiers_empty_mid, false).unwrap(),
            d("100.1")
        );

        let tiers_lcm = vec![TickTier {
            up_to_price: None,
            tick: d("0.05"),
        }];
        assert_eq!(
            effective_tick_size_at(d("10"), d("0.02"), &tiers_lcm).unwrap(),
            d("0.1")
        );
        assert_eq!(
            quantize_price_for_ticks(d("10.09"), d("0.02"), &tiers_lcm, true).unwrap(),
            d("10")
        );
        assert_eq!(
            quantize_price_for_ticks(d("10.01"), d("0.02"), &tiers_lcm, false).unwrap(),
            d("10.1")
        );

        let bounded = vec![TickTier {
            up_to_price: Some(d("100")),
            tick: d("0.01"),
        }];
        assert!(quantize_price_for_ticks(d("100.01"), d("0.01"), &bounded, false).is_err());
        assert!(quantize_price_for_ticks(d("0.005"), d("0.01"), &[], true).is_err());

        // Carbon P1-1 Counterexample A: sell crossing into higher tier must land on tightest valid
        // tick (10.10, NOT 10.20), including when tier 1 is bounded at up_to_price = 10.10.
        let tiers_sell_cross = vec![
            TickTier {
                up_to_price: Some(d("10.09")),
                tick: d("0.07"),
            },
            TickTier {
                up_to_price: None,
                tick: d("0.10"),
            },
        ];
        assert_eq!(
            quantize_price_for_ticks(d("10.08485"), d("0.01"), &tiers_sell_cross, false).unwrap(),
            d("10.1")
        );
        let tiers_sell_bounded = vec![
            TickTier {
                up_to_price: Some(d("10.09")),
                tick: d("0.07"),
            },
            TickTier {
                up_to_price: Some(d("10.10")),
                tick: d("0.10"),
            },
        ];
        assert_eq!(
            quantize_price_for_ticks(d("10.08485"), d("0.01"), &tiers_sell_bounded, false).unwrap(),
            d("10.1")
        );
        // Exact-multiple tier boundary on sell must advance strictly past prev_upper.
        let tiers_exact_bound = vec![
            TickTier {
                up_to_price: Some(d("10.00")),
                tick: d("0.07"),
            },
            TickTier {
                up_to_price: None,
                tick: d("0.10"),
            },
        ];
        assert_eq!(
            quantize_price_for_ticks(d("9.99"), d("0.01"), &tiers_exact_bound, false).unwrap(),
            d("10.1")
        );

        // Carbon P1-1 Counterexample B: buy below a coarse tier's first tick steps down into
        // lower tier instead of bailing on ticks == 0.
        let tiers_buy_coarse = vec![
            TickTier {
                up_to_price: Some(d("0.50")),
                tick: d("0.01"),
            },
            TickTier {
                up_to_price: None,
                tick: d("1.00"),
            },
        ];
        assert_eq!(
            quantize_price_for_ticks(d("0.75"), d("0.01"), &tiers_buy_coarse, true).unwrap(),
            d("0.5")
        );
        let tiers_buy_lcm = vec![
            TickTier {
                up_to_price: Some(d("0.32")),
                tick: d("0.05"),
            },
            TickTier {
                up_to_price: None,
                tick: d("0.25"),
            },
        ];
        assert_eq!(
            quantize_price_for_ticks(d("0.322"), d("0.02"), &tiers_buy_lcm, true).unwrap(),
            d("0.3")
        );
        // Buy below tier 0's own first tick still fails closed.
        let tiers_tier0_coarse = vec![TickTier {
            up_to_price: None,
            tick: d("1.00"),
        }];
        assert!(quantize_price_for_ticks(d("0.40"), d("0.01"), &tiers_tier0_coarse, true).is_err());
    }
}
