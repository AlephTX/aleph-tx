//! Fixed-point and basis-point transparent newtypes (`PriceTicks`, `SizeLots`, `Bps`).

use serde::{Deserialize, Serialize};
use std::fmt;

/// Discrete price measured in integer venue ticks (`#[repr(transparent)]`).
#[repr(transparent)]
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct PriceTicks(pub i64);

impl PriceTicks {
    pub const ZERO: Self = Self(0);

    #[inline]
    pub const fn new(ticks: i64) -> Self {
        Self(ticks)
    }

    #[inline]
    pub const fn get(self) -> i64 {
        self.0
    }

    #[inline]
    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }

    #[inline]
    pub const fn is_positive(self) -> bool {
        self.0 > 0
    }

    #[inline]
    pub const fn checked_add(self, rhs: Self) -> Option<Self> {
        match self.0.checked_add(rhs.0) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    #[inline]
    pub const fn checked_sub(self, rhs: Self) -> Option<Self> {
        match self.0.checked_sub(rhs.0) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    #[inline]
    pub const fn saturating_add(self, rhs: Self) -> Self {
        Self(self.0.saturating_add(rhs.0))
    }

    #[inline]
    pub const fn saturating_sub(self, rhs: Self) -> Self {
        Self(self.0.saturating_sub(rhs.0))
    }

    #[inline]
    pub const fn checked_abs(self) -> Option<Self> {
        match self.0.checked_abs() {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    #[inline]
    pub const fn abs_diff(self, rhs: Self) -> u64 {
        self.0.abs_diff(rhs.0)
    }

    #[inline]
    pub const fn checked_mul_lots(self, lots: SizeLots) -> Option<i128> {
        (self.0 as i128).checked_mul(lots.0 as i128)
    }

    #[inline]
    pub fn to_price(self, tick_size: f64) -> f64 {
        (self.0 as f64) * tick_size
    }
}

impl fmt::Display for PriceTicks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Discrete order quantity measured in integer venue lots (`#[repr(transparent)]`).
#[repr(transparent)]
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct SizeLots(pub u64);

impl SizeLots {
    pub const ZERO: Self = Self(0);

    #[inline]
    pub const fn new(lots: u64) -> Self {
        Self(lots)
    }

    #[inline]
    pub const fn get(self) -> u64 {
        self.0
    }

    #[inline]
    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }

    #[inline]
    pub const fn checked_add(self, rhs: Self) -> Option<Self> {
        match self.0.checked_add(rhs.0) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    #[inline]
    pub const fn checked_sub(self, rhs: Self) -> Option<Self> {
        match self.0.checked_sub(rhs.0) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    #[inline]
    pub const fn saturating_add(self, rhs: Self) -> Self {
        Self(self.0.saturating_add(rhs.0))
    }

    #[inline]
    pub const fn saturating_sub(self, rhs: Self) -> Self {
        Self(self.0.saturating_sub(rhs.0))
    }

    #[inline]
    pub const fn checked_mul(self, factor: u64) -> Option<Self> {
        match self.0.checked_mul(factor) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    #[inline]
    pub fn to_size(self, lot_size: f64) -> f64 {
        (self.0 as f64) * lot_size
    }
}

impl fmt::Display for SizeLots {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Basis points (`1 bp = 1e-4`, `10_000 bps = 100%`) (`#[repr(transparent)]`).
#[repr(transparent)]
#[derive(Debug, Clone, Copy, Default, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Bps(pub f64);

impl Bps {
    pub const ZERO: Self = Self(0.0);
    pub const PER_UNIT: f64 = 10_000.0;

    #[inline]
    pub fn try_new(bps: f64) -> Option<Self> {
        bps.is_finite().then_some(Self(bps))
    }

    #[inline]
    pub fn from_ratio(ratio: f64) -> Option<Self> {
        let bps = ratio * Self::PER_UNIT;
        bps.is_finite().then_some(Self(bps))
    }

    #[inline]
    pub const fn get(self) -> f64 {
        self.0
    }

    #[inline]
    pub const fn is_finite(self) -> bool {
        self.0.is_finite()
    }

    #[inline]
    pub const fn as_fraction(self) -> f64 {
        self.0 / Self::PER_UNIT
    }

    #[inline]
    pub const fn as_multiplier(self) -> f64 {
        1.0 + (self.0 / Self::PER_UNIT)
    }

    #[inline]
    pub const fn abs(self) -> Self {
        Self(self.0.abs())
    }

    #[inline]
    pub fn checked_add(self, rhs: Self) -> Option<Self> {
        Self::try_new(self.0 + rhs.0)
    }

    #[inline]
    pub fn checked_sub(self, rhs: Self) -> Option<Self> {
        Self::try_new(self.0 - rhs.0)
    }

    #[inline]
    pub fn clamp(self, min: Self, max: Self) -> Self {
        Self(self.0.clamp(min.0, max.0))
    }
}

impl fmt::Display for Bps {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:.4} bps", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{align_of, size_of};

    #[test]
    fn transparent_layout_matches_primitives() {
        assert_eq!(size_of::<PriceTicks>(), size_of::<i64>());
        assert_eq!(align_of::<PriceTicks>(), align_of::<i64>());
        assert_eq!(size_of::<SizeLots>(), size_of::<u64>());
        assert_eq!(align_of::<SizeLots>(), align_of::<u64>());
        assert_eq!(size_of::<Bps>(), size_of::<f64>());
        assert_eq!(align_of::<Bps>(), align_of::<f64>());
    }

    #[test]
    fn price_ticks_checked_and_saturating_arithmetic() {
        let p1 = PriceTicks::new(100);
        let p2 = PriceTicks::new(25);
        assert_eq!(p1.checked_add(p2), Some(PriceTicks::new(125)));
        assert_eq!(p1.checked_sub(p2), Some(PriceTicks::new(75)));
        assert_eq!(p1.abs_diff(PriceTicks::new(-50)), 150);
        assert_eq!(
            PriceTicks::new(i64::MAX).checked_add(PriceTicks::new(1)),
            None
        );
        assert_eq!(
            PriceTicks::new(i64::MAX).saturating_add(PriceTicks::new(1)),
            PriceTicks::new(i64::MAX)
        );
        assert_eq!(
            PriceTicks::new(i64::MIN).saturating_sub(PriceTicks::new(1)),
            PriceTicks::new(i64::MIN)
        );
        assert_eq!(
            PriceTicks::new(200).checked_mul_lots(SizeLots::new(3)),
            Some(600)
        );
    }

    #[test]
    fn size_lots_checked_and_saturating_arithmetic() {
        let s1 = SizeLots::new(50);
        let s2 = SizeLots::new(80);
        assert_eq!(s1.checked_sub(s2), None);
        assert_eq!(s1.saturating_sub(s2), SizeLots::ZERO);
        assert_eq!(s2.checked_sub(s1), Some(SizeLots::new(30)));
        assert_eq!(SizeLots::new(u64::MAX).checked_add(SizeLots::new(1)), None);
        assert_eq!(
            SizeLots::new(u64::MAX).saturating_add(SizeLots::new(1)),
            SizeLots::new(u64::MAX)
        );
        assert_eq!(s1.checked_mul(4), Some(SizeLots::new(200)));
    }

    #[test]
    fn bps_conversions_and_finiteness_guards() {
        assert!(Bps::try_new(f64::NAN).is_none());
        assert!(Bps::try_new(f64::INFINITY).is_none());
        let b = Bps::from_ratio(0.0025).unwrap();
        assert!((b.get() - 25.0).abs() < 1e-12);
        assert!((b.as_fraction() - 0.0025).abs() < 1e-12);
        assert!((b.as_multiplier() - 1.0025).abs() < 1e-12);
        assert_eq!(
            b.checked_add(Bps::try_new(5.0).unwrap()).map(Bps::get),
            Some(30.0)
        );
        assert_eq!(
            b.checked_sub(Bps::try_new(30.0).unwrap()).map(Bps::get),
            Some(-5.0)
        );
    }
}
