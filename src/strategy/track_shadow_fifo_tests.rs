use super::tests::{t3_cfg, t3_touch};
use super::*;

fn fifo_session(delay: u64) -> Track03ShadowSession {
    let mut cfg = t3_cfg();
    let arm = &mut cfg.arms[0];
    arm.maker_activation_delay_ms = Some(delay);
    // Isolate queue progress from strategy-driven pulls on large prints.
    arm.strategy.sweep_print_pull_ratio = 1_000.0;
    arm.queue_ahead_fraction = 1.0;
    arm.strategy.quote_notional_usd = 200.5;
    arm.strategy.as_inventory_skew_gamma = 0.0;
    arm.strategy.vol_spread_mult = 0.0;
    arm.strategy.directional_markout_skew_mult = 0.0;
    arm.strategy.quiet_regime_min_spread_to_vol = 0.0;
    arm.strategy.quiet_regime_max_entry_vol_bps = None;
    Track03ShadowSession::new(cfg, utc_day_from_ms(FIFO_START)).unwrap()
}

const FIFO_START: u64 = 1_795_564_800_000;

#[test]
fn track03_fifo_independent_market_volume_oracle() {
    // Single level, no cancels. Any replenishment joins behind our quote.
    // An absolute book image and its trade are two views of the same change.
    let day = utc_day_from_ms(FIFO_START);
    for buy in [false, true] {
        for mask in 0..8 {
            let mut session = fifo_session(0);
            let mut now = FIFO_START;
            let mut displayed = 10.0;
            session
                .on_target_bbo(1006, now, t3_touch(99.98, 100.02, displayed, now), day)
                .unwrap();
            let mut traded: f64 = 0.0;
            for (batch, qty) in [6.0, 3.0, 2.0].into_iter().enumerate() {
                displayed = (displayed - qty).max(0.01);
                for image in [mask & (1 << batch) != 0, mask & (1 << batch) == 0] {
                    now += 1;
                    if image {
                        let mut touch = t3_touch(99.98, 100.02, 10.0, now);
                        if buy {
                            touch.ask_sz = displayed;
                        } else {
                            touch.bid_sz = displayed;
                        }
                        session.on_target_bbo(1006, now, touch, day).unwrap();
                    } else {
                        traded += qty;
                        session
                            .on_trade_print(Track03TradePrintInput {
                                symbol_id: 1006,
                                now_ms: now,
                                price: if buy { 100.02 } else { 99.98 },
                                size: qty,
                                is_buy_aggressor: buy,
                                recv_ms: now,
                                utc_day: day,
                            })
                            .unwrap();
                    }
                    let r = &session.report().arms[0];
                    let expected = (traded - 10.0).max(0.0) * if buy { -1.0 } else { 1.0 };
                    assert_eq!(
                        r.position_qty,
                        expected,
                        "buy={buy} mask={mask} event={} image={image}",
                        now - FIFO_START
                    );
                }
            }
        }
    }
}

#[test]
fn track03_arrival_between_callbacks_cannot_use_a_later_book() {
    let day = utc_day_from_ms(FIFO_START);
    for intermediate in [false, true] {
        let mut session = fifo_session(200);
        for (offset, size) in [(0, 10.0), (250, 10.0), (500, 4.0)] {
            if !intermediate && offset == 250 {
                continue;
            }
            let now = FIFO_START + offset;
            session
                .on_target_bbo(1006, now, t3_touch(99.98, 100.02, size, now), day)
                .unwrap();
        }
        for (offset, size, expected) in [(501, 6.0, 0.0), (502, 5.0, 1.0)] {
            let now = FIFO_START + offset;
            session
                .on_trade_print(Track03TradePrintInput {
                    symbol_id: 1006,
                    now_ms: now,
                    price: 99.98,
                    size,
                    is_buy_aggressor: false,
                    recv_ms: now,
                    utc_day: day,
                })
                .unwrap();
            assert_eq!(
                session.report().arms[0].position_qty,
                expected,
                "intermediate={intermediate} at {offset}"
            );
        }
    }
}
