//! All order ports in these tests are in-memory. Verify final submitted prices, including FX.
use super::test_support::{dec, test_book};
use super::*;
use crate::daily_loss::utc_day_from_ms;
use crate::runtime::pair_basis_portfolio::PairPortfolioConfig;
use crate::runtime::venue_port::adapters::SimVenuePort;
use crate::strategy::kalman_basis::SessionRegime;

const T: u64 = 1_797_609_600_000;

fn example() -> PairBasisConfig {
    let text = include_str!("../../config.pair_basis.multivenue_portfolio.example.toml");
    let portfolio: PairPortfolioConfig = toml::from_str(text).unwrap();
    let mut cfg = portfolio
        .expand_and_validate()
        .unwrap()
        .into_iter()
        .find(|(c, _)| c.pair_id == "arcus_xyz_coin")
        .unwrap()
        .0;
    assert!(cfg.dry_run);
    assert_eq!(cfg.leg1_edge_bounded_min_net_bps, Some(1.0));
    assert_eq!(cfg.first_leg_override, Some(LegRole::Hedge));
    cfg.dry_run = false;
    cfg.persist_ms = 0;
    cfg
}

async fn plan(
    cfg: PairBasisConfig,
    buy_primary: bool,
    fx: f64,
    high: &str,
    ticks: Option<(&str, &str)>,
) -> (PairStepOutcome, SimVenuePort, SimVenuePort) {
    let p = SimVenuePort::new(cfg.primary.clone(), 500.).unwrap();
    let h = SimVenuePort::new(cfg.hedge.clone(), 500.).unwrap();
    if let Some((pt, ht)) = ticks {
        p.set_tick_size(dec(pt));
        h.set_tick_size(dec(ht));
    }
    let low = test_book(T, "99.99", "100");
    let high = test_book(T, high, &(dec(high) + dec("0.01")).to_string());
    let (pb, hb) = if buy_primary {
        (low, high)
    } else {
        (high, low)
    };
    p.set_book(pb);
    h.set_book(hb);
    let mut c =
        PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 1000., utc_day_from_ms(T), None)
            .unwrap();
    let result = c
        .step(T, Some(FxQuote::new(fx, 1., T)), SessionRegime::UsRth)
        .await
        .unwrap();
    (result, p, h)
}

#[tokio::test]
async fn entry_floor_charges_both_legs_at_wire_limits() {
    let (out, p, h) = plan(example(), true, 1., "100.20", Some(("0.01", "0.01"))).await;
    assert!(
        matches!(out, PairStepOutcome::PairedExecuted { kind: "enter", .. }),
        "{out:?}"
    );
    assert_eq!(p.submitted_orders()[0].limit_price, dec("100.08"));
    assert_eq!(h.submitted_orders()[0].limit_price, dec("100.16"));
}

#[tokio::test]
async fn entry_floor_rejects_unmarketable_ioc_before_first_order_including_shadow() {
    for shadow in [false, true] {
        let mut cfg = example();
        cfg.dry_run = shadow;
        let (out, p, h) = plan(cfg, true, 1., "100.14", Some(("0.01", "0.01"))).await;
        assert_eq!(
            out,
            PairStepOutcome::Hold {
                reason: "entry_net_edge_floor".into()
            }
        );
        assert!(p.submitted_orders().is_empty() && h.submitted_orders().is_empty());
    }
}

#[tokio::test]
async fn entry_floor_two_directions_first_legs_fx_and_price_grids() {
    use rust_decimal::prelude::ToPrimitive;
    for first in [LegRole::Primary, LegRole::Hedge] {
        for buy in [true, false] {
            for fx in [0.9997, 1., 1.0003] {
                for ticks in [None, Some(("0.01", "0.02")), Some(("0.02", "0.01"))] {
                    let mut cfg = example();
                    cfg.first_leg_override = Some(first);
                    let (out, p, h) = plan(cfg, buy, fx, "100.20", ticks).await;
                    assert!(
                        matches!(out, PairStepOutcome::PairedExecuted { kind: "enter", .. }),
                        "{first:?} {buy} {fx} {ticks:?} {out:?}"
                    );
                    let pp = p.submitted_orders()[0].limit_price;
                    let hp = h.submitted_orders()[0].limit_price;
                    if let Some((pt, ht)) = ticks {
                        assert_eq!(pp % dec(pt), Decimal::ZERO);
                        assert_eq!(hp % dec(ht), Decimal::ZERO);
                    }
                    // Independent calculation from the wire orders, with each fee on its own notional.
                    let p_native = pp.to_f64().unwrap();
                    let h_native = hp.to_f64().unwrap();
                    let (bid, ask) = if buy {
                        (h_native, p_native)
                    } else {
                        (p_native, h_native)
                    };
                    assert!(bid >= 100.20 * 0.9992 - 1e-10 && ask <= 100.08 + 1e-10);
                    let (p, h) = (p_native * fx, h_native);
                    let (sale, cost) = if buy { (h, p) } else { (p, h) };
                    let net = ((sale - cost) * 10_000. - 4.50 * p - 1.80 * h) / cost;
                    assert!(net >= 1. - 1e-9, "{first:?} {buy} {fx} {ticks:?} {net}");
                }
            }
        }
    }
}

#[tokio::test]
async fn entry_floor_preserves_static_protection_and_opt_out() {
    for first in [LegRole::Primary, LegRole::Hedge] {
        let mut cfg = example();
        cfg.first_leg_override = Some(first);
        let grids = Some(("0.01", "0.01"));
        let (_, p, h) = plan(cfg.clone(), true, 1., "100.50", grids).await;
        assert_eq!(p.submitted_orders()[0].limit_price, dec("100.08"));
        assert_eq!(h.submitted_orders()[0].limit_price, dec("100.42"));
        cfg.slippage_bps = 15.;
        let (out, p, h) = plan(cfg.clone(), true, 1., "100.20", grids).await;
        assert!(
            matches!(out,PairStepOutcome::Hold {ref reason} if reason=="entry_net_edge_floor"),
            "{out:?}"
        );
        assert!(p.submitted_orders().is_empty() && h.submitted_orders().is_empty());
        cfg.leg1_edge_bounded_min_net_bps = None;
        let (_, p, h) = plan(cfg, true, 1., "100.20", grids).await;
        assert_eq!(p.submitted_orders()[0].limit_price, dec("100.15"));
        assert_eq!(h.submitted_orders()[0].limit_price, dec("100.05"));
    }
}

#[test]
fn entry_floor_fails_closed_for_invalid_inputs_and_respects_cap() {
    let mut cfg = example();
    let p = test_book(T, "99.99", "100");
    let h = test_book(T, "101", "101.01");
    let mut ctx = PairLimitContext {
        first_leg: LegRole::Primary,
        direction_primary_buy: true,
        reduce_only: false,
        timed_out: false,
        effective_exit_bp: 0.,
        eval_primary: &p,
        hedge_book: &h,
        primary_price_scale: Decimal::ONE,
        primary_native_limit: dec("101"),
        hedge_native_limit: dec("100.9"),
    };
    assert_eq!(cfg.bound_pair_limits(ctx), (dec("100.35"), dec("100.9")));
    assert!(cfg.bounded_entry_limits(ctx, |_, _, _| None).is_none());
    assert!(
        cfg.bounded_entry_limits(ctx, |_, px, buy| Some(if buy {
            px + dec("0.01")
        } else {
            px
        }))
        .is_none()
    );
    assert!(
        cfg.bounded_entry_limits(ctx, |_, px, buy| Some(if buy {
            px
        } else {
            px - dec("0.01")
        }))
        .is_none()
    );
    for scale in [Decimal::ZERO, Decimal::NEGATIVE_ONE, Decimal::MAX] {
        assert_eq!(
            cfg.bound_pair_limits(PairLimitContext {
                primary_price_scale: scale,
                ..ctx
            }),
            Default::default()
        );
    }
    ctx.primary_native_limit = dec("100.15");
    // A 100.12 sell touch with 15 bp protection permits a sale below the 100 buy touch.
    let tight = test_book(T, "100.12", "100.13");
    ctx.hedge_native_limit = tight.bid_px * dec("0.9985");
    assert_eq!(
        cfg.bound_pair_limits(PairLimitContext {
            hedge_book: &tight,
            ..ctx
        }),
        Default::default()
    );
    ctx.hedge_native_limit = dec("100.9");
    for fee in [f64::NAN, -1., 5_000., f64::MAX] {
        cfg.hedge.taker_fee_bps = fee;
        assert_eq!(cfg.bound_pair_limits(ctx), Default::default());
    }
}
