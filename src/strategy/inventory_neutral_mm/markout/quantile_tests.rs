use super::*;

#[test]
fn quantile_floor_ages_each_fill_of_each_side_independently() {
    let start = Instant::now();
    let due = start + Duration::from_secs(1);
    let limit = Duration::from_millis(100);
    let mut tracker = MarkoutTracker::new(1.0, 20.0, -1.0).with_side_samples(Some(limit));
    let orders = OrderTracker::new();
    for i in 0..u64::from(MIN_SAMPLES) {
        for (side, price, offset) in [(OrderSide::Buy, 100.0, 1), (OrderSide::Sell, 98.0, 20)] {
            tracker.enqueue(FillPrint {
                sequence: i + offset,
                side,
                price,
                size: 1.0,
                at: start,
            });
        }
    }
    tracker.update_fresh(&orders, 99.0, due);
    // Active bids gain 8 newer -10 bps marks, asks get only one.
    let later = Duration::from_millis(50);
    for i in 0..u64::from(MIN_SAMPLES) {
        tracker.enqueue(FillPrint {
            sequence: 40 + i,
            side: OrderSide::Buy,
            price: 100.0,
            size: 1.0,
            at: start + later,
        });
    }
    tracker.enqueue(FillPrint {
        sequence: 60,
        side: OrderSide::Sell,
        price: 98.0,
        size: 1.0,
        at: start + later,
    });
    tracker.update_fresh(&orders, 99.9, due + later);
    let at_limit = tracker.adverse_quantile_loss_bps(due + limit, 0.25, None);
    assert!((at_limit[0] - 100.0).abs() < 1e-8 && at_limit[1] > 100.0);
    let aged = tracker.adverse_quantile_loss_bps(due + limit + Duration::from_nanos(1), 0.25, None);
    assert!(
        (aged[0] - 10.0).abs() < 1e-8,
        "fresh bid fills imply 10 bps, got {aged:?}"
    );
    assert_eq!(
        aged[1], 0.0,
        "one fresh ask cannot warm its eight-fill reserve"
    );
}

#[test]
fn wrapped_curve_quantile_uses_fresh_tail_and_inclusive_age_boundary() {
    let start = Instant::now();
    let mut ring = HorizonRing::default();
    for i in 0_u32..64 {
        ring.record(
            f64::from(i),
            start + Duration::from_millis(u64::from(i)),
            None,
        );
    }
    let now = start + Duration::from_millis(63);
    assert_eq!(ring.quantile(now, 0.5, None), Some(47.5));
    let limit = Duration::from_millis(7);
    assert_eq!(ring.quantile(now, 0.5, Some(limit)), Some(59.5));
    assert_eq!(
        ring.quantile(now, 0.5, Some(limit - Duration::from_nanos(1))),
        None
    );
}
