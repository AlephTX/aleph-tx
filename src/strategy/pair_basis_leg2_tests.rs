//! Unit, Hyperliquid wire-quantization parity, and 50,000-case property oracle tests for
//! [`super::plan_cap_compliant_slices`] and [`super::is_slice_venue_legal`].

use super::*;
use crate::exchanges::hyperliquid::{PerpAsset, PerpOrder, TimeInForce};
use crate::runtime::venue_port::quantize_price_for_tick;
use rust_decimal::prelude::ToPrimitive;
use std::str::FromStr;

fn d(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

#[test]
fn cap_slices_pack_leading_partials_and_enforce_position_aware_legality() {
    let mk_req = |total: &str,
                  pos: &str,
                  px: &str,
                  step: &str,
                  min_sz: &str,
                  min_ntl: f64,
                  cap: f64,
                  exempt: bool| SlicePlanRequest {
        total_qty: d(total),
        leg_pos: d(pos),
        is_buy: true,
        reduce_only: true,
        full_close_min_size_exempt: exempt,
        cap_px_usd: d(px),
        min_notional_px_usd: d(px),
        step_size: d(step),
        min_order_size: d(min_sz),
        min_order_notional_usd: min_ntl,
        max_order_usd: cap,
    };

    // Carbon P1-2 Counterexample A (full close, Arcus exempt): [1.2, 0.1].
    let s_a = plan_cap_compliant_slices(mk_req(
        "1.3", "-1.3", "15.42", "0.1", "1.0", 5.0, 20.0, true,
    ))
    .unwrap();
    assert_eq!(
        s_a,
        SlicePlan {
            slices: vec![d("1.2"), d("0.1")],
            complete: true,
        }
    );

    // Carbon P1-2 Counterexample B (full close, TradeXyz non-exempt min_size=0.01): [0.14, 0.01].
    let s_b = plan_cap_compliant_slices(mk_req(
        "0.15", "-0.15", "101.00", "0.01", "0.01", 10.0, 15.0, false,
    ))
    .unwrap();
    assert_eq!(
        s_b,
        SlicePlan {
            slices: vec![d("0.14"), d("0.01")],
            complete: true,
        }
    );

    // Partial exit (-0.30 closing 0.15 at $101, cap=$15, min_notional=$10): CANNOT emit 0.01 tail;
    // returns maximal legal prefix [0.14] with complete=false.
    let s_part = plan_cap_compliant_slices(mk_req(
        "0.15", "-0.30", "101.00", "0.01", "0.01", 10.0, 15.0, false,
    ))
    .unwrap();
    assert_eq!(
        s_part,
        SlicePlan {
            slices: vec![d("0.14")],
            complete: false,
        }
    );

    // Non-exempt TradeXyz full-close with min_size=0.5, min_notional=10, cap=12, px=10, total=1.5:
    // naive max-packing [1.2, 0.3] violates min_size=0.5 on final slice; exact planner yields [1.0, 0.5].
    let s_ne = plan_cap_compliant_slices(mk_req(
        "1.5", "-1.5", "10.0", "0.1", "0.5", 10.0, 12.0, false,
    ))
    .unwrap();
    assert_eq!(
        s_ne,
        SlicePlan {
            slices: vec![d("1.0"), d("0.5")],
            complete: true,
        }
    );

    // Balanced slicing preserved when every balanced slice clears partial minimums.
    let s_bal = plan_cap_compliant_slices(mk_req(
        "0.199", "-0.500", "105.26", "0.001", "0.001", 10.0, 20.0, false,
    ))
    .unwrap();
    assert_eq!(
        s_bal,
        SlicePlan {
            slices: vec![d("0.100"), d("0.099")],
            complete: true,
        }
    );

    // 3-slice packing for full close.
    let s_3 = plan_cap_compliant_slices(mk_req(
        "2.5", "-2.5", "16.00", "0.1", "1.0", 5.0, 20.0, true,
    ))
    .unwrap();
    assert_eq!(
        s_3,
        SlicePlan {
            slices: vec![d("1.2"), d("1.2"), d("0.1")],
            complete: true,
        }
    );

    // Fail-closed error checks: single step > cap, reduce_only opposing/oversized, non-finite inputs, unaligned step.
    assert_eq!(
        plan_cap_compliant_slices(mk_req(
            "0.1", "-0.1", "250.00", "0.1", "0.1", 5.0, 20.0, false
        )),
        Err("single_step_exceeds_max_order_usd")
    );
    assert_eq!(
        plan_cap_compliant_slices(mk_req(
            "0.15", "-0.10", "100.00", "0.01", "0.01", 10.0, 20.0, false
        )),
        Err("reduce_only_exceeds_or_opposes_position")
    );
    assert_eq!(
        plan_cap_compliant_slices(mk_req(
            "0.15", "0.15", "100.00", "0.01", "0.01", 10.0, 20.0, false
        )),
        Err("reduce_only_exceeds_or_opposes_position")
    );
    assert_eq!(
        plan_cap_compliant_slices(mk_req(
            "0.15",
            "-0.30",
            "100.00",
            "0.01",
            "0.01",
            f64::NAN,
            20.0,
            false
        )),
        Err("invalid_cap_slice_inputs")
    );
    assert_eq!(
        plan_cap_compliant_slices(mk_req(
            "0.155", "-0.30", "100.00", "0.01", "0.01", 10.0, 20.0, false
        )),
        Err("invalid_cap_slice_inputs")
    );
    assert_eq!(
        plan_cap_compliant_slices(mk_req(
            "0.01", "-0.16", "101.00", "0.01", "0.01", 10.0, 15.0, false
        )),
        Err("no_feasible_cap_compliant_slice")
    );
}

#[test]
fn hyperliquid_perp_asset_normalize_matches_venue_port_quantize_limit_price() {
    let prices = [
        "99.750",
        "99.751",
        "99.760",
        "99.761",
        "99.9999",
        "100.0003775",
        "100.0094",
        "100.0104025",
        "100.750",
        "10.0001",
        "0.00123456",
        "99999.1",
    ];
    for sz_decimals in [0_u32, 1, 2, 3, 4] {
        let asset = PerpAsset {
            name: "xyz:PARITY".to_owned(),
            sz_decimals,
            max_leverage: 5,
            is_delisted: false,
            growth_mode: None,
            deployer_fee_scale: None,
        };
        let qty = Decimal::new(1, sz_decimals);
        for raw_s in prices {
            let raw = d(raw_s);
            let tick = asset.price_tick_at(raw).unwrap();
            for is_buy in [true, false] {
                let q_port = quantize_price_for_tick(raw, tick, is_buy);
                let norm = asset.normalize_order(PerpOrder {
                    is_buy,
                    limit_price: raw,
                    size: qty,
                    reduce_only: false,
                    time_in_force: TimeInForce::Ioc,
                    client_order_id: None,
                });
                if q_port == Decimal::ZERO {
                    assert!(
                        norm.is_err(),
                        "sub-tick buy must fail normalize too: sz_decimals={sz_decimals} raw={raw_s}"
                    );
                } else {
                    assert_eq!(
                        q_port,
                        norm.unwrap().limit_price,
                        "sz_decimals={sz_decimals} raw={raw_s} is_buy={is_buy}"
                    );
                }
            }
        }
    }
}

#[test]
fn property_oracle_50k_slice_plans_are_exact_if_and_only_if() {
    fn oracle_complete_exists(
        total: u128,
        min_partial: u128,
        min_final: u128,
        max_steps: u128,
    ) -> bool {
        if max_steps == 0 {
            return false;
        }
        for k in 1..=(MAX_CAP_COMPLIANT_SLICES as u128) {
            if k == 1 {
                if total >= min_final && total <= max_steps {
                    return true;
                }
            } else if max_steps >= min_partial {
                let lo = (k - 1)
                    .saturating_mul(min_partial)
                    .saturating_add(min_final);
                let hi = k.saturating_mul(max_steps);
                if total >= lo && total <= hi {
                    return true;
                }
            }
        }
        false
    }

    let mut rng: u64 = 0x5EED_CAFE_BABA_1234;
    let mut next_u64 = || -> u64 {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let steps_pool = [d("1"), d("0.1"), d("0.01"), d("0.001")];
    let mut complete_count = 0usize;
    let mut prefix_count = 0usize;
    let mut err_count = 0usize;

    for _ in 0..50_000 {
        let step_size = steps_pool[(next_u64() as usize) % steps_pool.len()];
        let total_steps = 1 + (next_u64() % 240) as u128;
        let total_qty = (Decimal::from(total_steps) * step_size).normalize();
        let reduce_only = (next_u64() & 1) == 1;
        let is_buy = (next_u64() & 1) == 1;
        let full_close_exempt = (next_u64() & 1) == 1;
        let extra_steps = if reduce_only && (next_u64() % 3 != 0) {
            0_u128
        } else {
            1 + (next_u64() % 80) as u128
        };
        let pos_steps = total_steps + extra_steps;
        let leg_pos = if reduce_only {
            let mag = (Decimal::from(pos_steps) * step_size).normalize();
            if is_buy { -mag } else { mag }
        } else {
            Decimal::ZERO
        };
        let px_cents = 100 + (next_u64() % 25_000) as i64;
        let cap_px_usd = Decimal::new(px_cents, 2);
        let min_notional_px_usd = if (next_u64() & 3) == 0 {
            (cap_px_usd * d("0.998")).normalize()
        } else {
            cap_px_usd
        };
        let min_size_steps = 1 + (next_u64() % 12) as u128;
        let min_order_size = (Decimal::from(min_size_steps) * step_size).normalize();
        let min_order_notional_usd = ((next_u64() % 15) as f64) + 1.0;
        let max_order_usd = ((next_u64() % 40) as f64) + 2.0;

        let req = SlicePlanRequest {
            total_qty,
            leg_pos,
            is_buy,
            reduce_only,
            full_close_min_size_exempt: full_close_exempt,
            cap_px_usd,
            min_notional_px_usd,
            step_size,
            min_order_size,
            min_order_notional_usd,
            max_order_usd,
        };
        let (exp_size_steps, exp_partial_steps) = leg_min_step_floors(
            step_size,
            min_order_size,
            min_order_notional_usd,
            min_notional_px_usd,
        )
        .unwrap();
        let is_full_close = reduce_only && extra_steps == 0;
        let exp_final_steps = if is_full_close {
            if full_close_exempt { 1 } else { exp_size_steps }
        } else {
            exp_partial_steps
        };
        let cap_dec = Decimal::from_f64_retain(max_order_usd).unwrap();
        let mut exp_max_steps = 0_u128;
        let approx = (cap_dec / (cap_px_usd * step_size))
            .trunc()
            .to_u128()
            .unwrap_or(0);
        let mut probe = approx.saturating_add(2);
        while probe > 0 {
            if (Decimal::from(probe) * step_size) * cap_px_usd <= cap_dec {
                exp_max_steps = probe;
                break;
            }
            probe -= 1;
        }
        let exp_complete = oracle_complete_exists(
            total_steps,
            exp_partial_steps,
            exp_final_steps,
            exp_max_steps,
        );

        match plan_cap_compliant_slices(req) {
            Ok(plan) => {
                assert!(!plan.slices.is_empty());
                assert!(plan.slices.len() <= MAX_CAP_COMPLIANT_SLICES);
                assert_eq!(plan.complete, exp_complete, "req={req:?} plan={plan:?}");
                let mut rem_pos = leg_pos;
                let mut sum = Decimal::ZERO;
                for &s in &plan.slices {
                    assert!(
                        is_slice_venue_legal(s, rem_pos, &req),
                        "illegal slice {s} under rem_pos={rem_pos} req={req:?} plan={plan:?}"
                    );
                    sum += s;
                    rem_pos += if is_buy { s } else { -s };
                }
                if plan.complete {
                    assert_eq!(sum, total_qty);
                    complete_count += 1;
                } else {
                    assert!(sum < total_qty);
                    let m = (total_steps / exp_partial_steps).min(MAX_CAP_COMPLIANT_SLICES as u128);
                    let mut exp_cover = total_steps.min(m * exp_max_steps);
                    let rem = total_steps.saturating_sub(exp_cover);
                    if rem > 0
                        && !is_steps_completable(
                            rem,
                            exp_max_steps,
                            exp_partial_steps,
                            exp_final_steps,
                        )
                        && let Some(target_rem) = min_completable_steps_at_or_above(
                            rem,
                            exp_max_steps,
                            exp_partial_steps,
                            exp_final_steps,
                        )
                        && total_steps > target_rem
                    {
                        let safe_cover = total_steps - target_rem;
                        let safe_k = safe_cover.div_ceil(exp_max_steps);
                        if safe_k > 0
                            && safe_k <= MAX_CAP_COMPLIANT_SLICES as u128
                            && safe_k * exp_partial_steps <= safe_cover
                        {
                            exp_cover = safe_cover;
                        }
                    }
                    assert_eq!(sum, (Decimal::from(exp_cover) * step_size).normalize());
                    prefix_count += 1;
                }
            }
            Err(_) => {
                assert!(
                    !exp_complete,
                    "planner returned Err when oracle found complete plan: {req:?}"
                );
                assert!(
                    exp_max_steps == 0
                        || (total_steps <= exp_max_steps && total_steps < exp_final_steps)
                        || (total_steps > exp_max_steps && exp_max_steps < exp_partial_steps),
                    "unexpected Err when a legal prefix exists: {req:?}"
                );
                err_count += 1;
            }
        }
    }
    assert!(complete_count > 1_000 && prefix_count > 1_000 && err_count > 1_000);
}

#[path = "pair_basis_leg2_e2e_tests.rs"]
mod e2e;

#[path = "pair_basis_leg2_carbon_tests.rs"]
mod carbon_r1;

#[path = "pair_basis_hardening_tests.rs"]
mod hardening;
