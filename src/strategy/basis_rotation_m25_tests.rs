//! Milestone 25A unit tests for closed-loop challenger capture, realized net rotation gain,
//! priority window expiration penalties, unpriced fills, conservation invariants, and M24 JSON
//! backward compatibility.

use super::super::*;

#[test]
fn m25_a_closed_loop_conversion_slippage_expiration_unpriced_and_serde_compat() {
    let mut acc = RotationAttributionAccumulator::default();
    let slots = ["BTC", "ETH", "SOL"];

    // 1. Zero-slippage exact identity:
    //    incumbent rotates $100 with 4.0 bps sacrifice; challenger captures $100 at 20.0 bps
    //    net entry edge (exit_floor = -2.0 bps) -> expected = (20 - 2) * 1.0 - 4 = 14.0 bps.
    acc.record_rotation(RotationEvent {
        incumbent_slot_idx: 0,
        challenger_slot_idx: 1,
        is_partial: false,
        downsized_challenger: false,
        rotated_notional_usd: 100.0,
        realized_sacrifice_bps: 4.0,
        expected_net_gain_bps: 14.0,
    });
    acc.record_challenger_capture(
        PendingChallengerCapture {
            incumbent_slot_idx: 0,
            challenger_slot_idx: 1,
            rotated_notional_usd: 100.0,
            realized_sacrifice_bps: 4.0,
            expected_exit_bp_floor: -2.0,
            armed_ms: 1_000,
            until_ms: 61_000,
        },
        ChallengerCaptureFill {
            captured_notional_usd: 100.0,
            realized_net_entry_edge_bps: Some(20.0),
        },
    );

    let s1 = acc.finalize(&slots).expect("summary present");
    assert!(s1.conservation_invariants_hold());
    assert_eq!(s1.total_rotations, 1);
    assert_eq!(s1.total_challengers_filled, 1);
    assert_eq!(s1.total_priority_windows_expired, 0);
    assert!((s1.total_captured_challenger_notional_usd - 100.0).abs() < 1e-12);
    assert!((s1.realized_challenger_entry_edge_bps - 20.0).abs() < 1e-12);
    assert!(
        (s1.realized_net_rotation_gain_bps - s1.expected_net_gain_bps).abs() < 1e-12,
        "zero-slippage realized gain must equal expected gain: real={} exp={}",
        s1.realized_net_rotation_gain_bps,
        s1.expected_net_gain_bps
    );

    // 2. Partial fill + adverse slippage on same pair (BTC -> ETH):
    //    rotated $100 with 3.0 bps sacrifice; challenger captures $50 at 14.0 bps (exit_floor = 0)
    //    -> scale_ratio = 0.5, realized gain = 14.0 * 0.5 - 3.0 = 4.0 bps.
    acc.record_rotation(RotationEvent {
        incumbent_slot_idx: 0,
        challenger_slot_idx: 1,
        is_partial: true,
        downsized_challenger: true,
        rotated_notional_usd: 100.0,
        realized_sacrifice_bps: 3.0,
        expected_net_gain_bps: 12.0,
    });
    acc.record_challenger_capture(
        PendingChallengerCapture {
            incumbent_slot_idx: 0,
            challenger_slot_idx: 1,
            rotated_notional_usd: 100.0,
            realized_sacrifice_bps: 3.0,
            expected_exit_bp_floor: 0.0,
            armed_ms: 70_000,
            until_ms: 130_000,
        },
        ChallengerCaptureFill {
            captured_notional_usd: 50.0,
            realized_net_entry_edge_bps: Some(14.0),
        },
    );

    // 3. Expired priority window on (BTC -> SOL): rotated $200 with 5.0 bps sacrifice -> -5.0 bps.
    acc.record_rotation(RotationEvent {
        incumbent_slot_idx: 0,
        challenger_slot_idx: 2,
        is_partial: false,
        downsized_challenger: false,
        rotated_notional_usd: 200.0,
        realized_sacrifice_bps: 5.0,
        expected_net_gain_bps: 10.0,
    });
    acc.record_priority_window_expired(PendingChallengerCapture {
        incumbent_slot_idx: 0,
        challenger_slot_idx: 2,
        rotated_notional_usd: 200.0,
        realized_sacrifice_bps: 5.0,
        expected_exit_bp_floor: 0.0,
        armed_ms: 140_000,
        until_ms: 200_000,
    });

    // 4. Unpriced conversion on (ETH -> SOL): counts fill & notional without fabricating 0 bps.
    acc.record_rotation(RotationEvent {
        incumbent_slot_idx: 1,
        challenger_slot_idx: 2,
        is_partial: false,
        downsized_challenger: false,
        rotated_notional_usd: 100.0,
        realized_sacrifice_bps: 2.0,
        expected_net_gain_bps: 8.0,
    });
    acc.record_challenger_capture(
        PendingChallengerCapture {
            incumbent_slot_idx: 1,
            challenger_slot_idx: 2,
            rotated_notional_usd: 100.0,
            realized_sacrifice_bps: 2.0,
            expected_exit_bp_floor: 0.0,
            armed_ms: 210_000,
            until_ms: 270_000,
        },
        ChallengerCaptureFill {
            captured_notional_usd: 80.0,
            realized_net_entry_edge_bps: None,
        },
    );

    // 5. Still-open unresolved capture passed to `finalize_with_unresolved` (non-mutating).
    acc.record_rotation(RotationEvent {
        incumbent_slot_idx: 0,
        challenger_slot_idx: 2,
        is_partial: false,
        downsized_challenger: false,
        rotated_notional_usd: 100.0,
        realized_sacrifice_bps: 6.0,
        expected_net_gain_bps: 9.0,
    });
    let unresolved = [PendingChallengerCapture {
        incumbent_slot_idx: 0,
        challenger_slot_idx: 2,
        rotated_notional_usd: 100.0,
        realized_sacrifice_bps: 6.0,
        expected_exit_bp_floor: 0.0,
        armed_ms: 280_000,
        until_ms: 340_000,
    }];
    assert!(unresolved[0].is_within_window(280_000));
    assert!(unresolved[0].is_within_window(339_999));
    assert!(!unresolved[0].is_within_window(340_000));
    let zero_cd = PendingChallengerCapture {
        armed_ms: 500,
        until_ms: 500,
        ..unresolved[0]
    };
    assert!(zero_cd.is_within_window(500));
    assert!(!zero_cd.is_within_window(501));

    let s = acc
        .finalize_with_unresolved(&slots, &unresolved)
        .expect("summary present");
    assert!(s.conservation_invariants_hold());
    assert_eq!(s.total_rotations, 5);
    assert_eq!(s.total_challengers_filled, 3);
    assert_eq!(s.total_priority_windows_expired, 2);
    assert!((s.total_captured_challenger_notional_usd - 230.0).abs() < 1e-12);
    // Priced captured notional = 100 (@20) + 50 (@14) = 150 -> weighted mean = 2700 / 150 = 18.0.
    assert!((s.realized_challenger_entry_edge_bps - 18.0).abs() < 1e-12);
    // Priced realized gain denominator = 100 (@14) + 100 (@4) + 200 (@-5) + 100 (@-6) = 500
    // Numerator = 1400 + 400 - 1000 - 600 = +200 -> +0.40 bps.
    assert!((s.realized_net_rotation_gain_bps - 0.4).abs() < 1e-12);

    // Pair-level check for BTC->ETH: 2 fills, 0 expired, captured=150, entry_edge=18, real_gain=9.0.
    let p_btc_eth = s
        .pairs
        .iter()
        .find(|p| p.incumbent_symbol == "BTC" && p.challenger_symbol == "ETH")
        .expect("BTC->ETH pair");
    assert_eq!(p_btc_eth.rotations, 2);
    assert_eq!(p_btc_eth.challengers_filled, 2);
    assert_eq!(p_btc_eth.priority_windows_expired, 0);
    assert!((p_btc_eth.realized_challenger_entry_edge_bps - 18.0).abs() < 1e-12);
    assert!((p_btc_eth.realized_net_rotation_gain_bps - 9.0).abs() < 1e-12);

    // Pair-level check for ETH->SOL (unpriced fill): 1 fill, captured=80, bps averages stay 0.0.
    let p_eth_sol = s
        .pairs
        .iter()
        .find(|p| p.incumbent_symbol == "ETH" && p.challenger_symbol == "SOL")
        .expect("ETH->SOL pair");
    assert_eq!(p_eth_sol.challengers_filled, 1);
    assert!((p_eth_sol.captured_challenger_notional_usd - 80.0).abs() < 1e-12);
    assert!((p_eth_sol.realized_challenger_entry_edge_bps - 0.0).abs() < 1e-12);
    assert!((p_eth_sol.realized_net_rotation_gain_bps - 0.0).abs() < 1e-12);

    // Backward-compatible M24 JSON deserialization (omits all M25A fields).
    let legacy_json = r#"{
        "total_rotations": 1,
        "total_partial_tranches": 0,
        "total_downsized_challengers": 0,
        "total_passive_preempts": 0,
        "total_rotated_notional_usd": 100.0,
        "realized_sacrifice_bps": 2.5,
        "expected_net_gain_bps": 10.0,
        "pairs": [{
            "incumbent_symbol": "BTC",
            "challenger_symbol": "ETH",
            "rotations": 1,
            "partial_tranches": 0,
            "downsized_challengers": 0,
            "passive_preempts": 0,
            "total_rotated_notional_usd": 100.0,
            "realized_sacrifice_bps": 2.5,
            "expected_net_gain_bps": 10.0
        }]
    }"#;
    let decoded: RotationAttributionSummary =
        serde_json::from_str(legacy_json).expect("legacy M24 JSON must deserialize");
    assert_eq!(decoded.total_challengers_filled, 0);
    assert_eq!(decoded.total_priority_windows_expired, 0);
    assert_eq!(decoded.total_captured_challenger_notional_usd, 0.0);
    assert_eq!(decoded.pairs[0].challengers_filled, 0);
}
