//! Hyperliquid `fast` (`f: true`) cancel flag wire encoding and hash vector tests.
//!
//! Vectors independently computed with `msgpack.packb(action)` + `keccak256` matching
//! `hyperliquid-python-sdk` `action_hash(action, vault_address=None, nonce=1740000000000)`.

use crate::exchanges::hyperliquid::{
    CancelAction, CancelByCloidAction, CancelByCloidWire, CancelWire, HyperliquidSigner,
    HyperliquidWsOp, Network, action_hash,
};
use serde_json::json;

const SAMPLE_CLOID: &str = "0x1234567890abcdef1234567890abcdef";
const SAMPLE_NONCE: u64 = 1_740_000_000_000;
const TEST_AGENT_KEY: &str = "0x0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[test]
fn cancel_actions_omit_f_by_default_and_match_python_sdk_vectors() {
    let cancel = CancelAction::new(vec![CancelWire { a: 110_002, o: 42 }]).unwrap();
    assert!(!cancel.f);
    assert_eq!(
        serde_json::to_value(&cancel).unwrap(),
        json!({"type": "cancel", "cancels": [{"a": 110_002, "o": 42}]})
    );
    let mp_normal = rmp_serde::to_vec_named(&cancel).unwrap();
    assert_eq!(
        hex::encode(&mp_normal),
        "82a474797065a663616e63656ca763616e63656c739182a161ce0001adb2a16f2a"
    );
    assert_eq!(
        hex::encode(action_hash(&cancel, None, SAMPLE_NONCE, None).unwrap()),
        "7a361c611f06dddfff8114b223d74bf3785398edbc77dde16fb3d9be268c4864"
    );

    let cancel_fast = cancel.with_fast(true);
    assert!(cancel_fast.f);
    assert_eq!(
        serde_json::to_value(&cancel_fast).unwrap(),
        json!({"type": "cancel", "cancels": [{"a": 110_002, "o": 42}], "f": true})
    );
    let mp_fast = rmp_serde::to_vec_named(&cancel_fast).unwrap();
    assert_eq!(
        hex::encode(&mp_fast),
        "83a474797065a663616e63656ca763616e63656c739182a161ce0001adb2a16f2aa166c3"
    );
    assert_eq!(
        hex::encode(action_hash(&cancel_fast, None, SAMPLE_NONCE, None).unwrap()),
        "498dabc0d473dcfd9fc7d5dd3232bdafc3ad956b46f7928c186a15122f36318a"
    );
}

#[test]
fn cancel_by_cloid_actions_fast_flag_serialization_and_hash_vectors() {
    let cloid_normal =
        CancelByCloidAction::new(vec![CancelByCloidWire::new(110_002, SAMPLE_CLOID).unwrap()])
            .unwrap();
    assert!(!cloid_normal.f);
    assert_eq!(
        serde_json::to_value(&cloid_normal).unwrap(),
        json!({"type": "cancelByCloid", "cancels": [{"asset": 110_002, "cloid": SAMPLE_CLOID}]})
    );
    let mp_normal = rmp_serde::to_vec_named(&cloid_normal).unwrap();
    assert_eq!(
        hex::encode(&mp_normal),
        "82a474797065ad63616e63656c4279436c6f6964a763616e63656c739182a56173736574ce0001adb2a5636c6f6964d92230783132333435363738393061626364656631323334353637383930616263646566"
    );
    assert_eq!(
        hex::encode(action_hash(&cloid_normal, None, SAMPLE_NONCE, None).unwrap()),
        "dba078854b36a8dd329ef4875cde139b38187ba9564113522a026e19bd9ef0ef"
    );

    let cloid_fast = cloid_normal.with_fast(true);
    assert!(cloid_fast.f);
    assert_eq!(
        serde_json::to_value(&cloid_fast).unwrap(),
        json!({"type": "cancelByCloid", "cancels": [{"asset": 110_002, "cloid": SAMPLE_CLOID}], "f": true})
    );
    let mp_fast = rmp_serde::to_vec_named(&cloid_fast).unwrap();
    assert_eq!(
        hex::encode(&mp_fast),
        "83a474797065ad63616e63656c4279436c6f6964a763616e63656c739182a56173736574ce0001adb2a5636c6f6964d92230783132333435363738393061626364656631323334353637383930616263646566a166c3"
    );
    assert_eq!(
        hex::encode(action_hash(&cloid_fast, None, SAMPLE_NONCE, None).unwrap()),
        "49a993c910887da2131ffc7209ce67d5767e43aa8ceef34b5d90937f49c90fa7"
    );
}

#[test]
fn signed_ws_ops_preserve_fast_flag_presence_and_omission() {
    let signer = HyperliquidSigner::from_private_key(TEST_AGENT_KEY).unwrap();
    let op_fast = HyperliquidWsOp::sign_cancel_by_cloid(
        &signer,
        Network::Mainnet,
        &CancelByCloidAction::new(vec![CancelByCloidWire::new(110_002, SAMPLE_CLOID).unwrap()])
            .unwrap()
            .with_fast(true),
        SAMPLE_NONCE,
        None,
        Some(SAMPLE_NONCE + 5_000),
    )
    .unwrap();
    let raw_fast = op_fast.encode_post(1).unwrap();
    let frame_fast: serde_json::Value = serde_json::from_str(&raw_fast).unwrap();
    assert_eq!(frame_fast["request"]["payload"]["action"]["f"], json!(true));

    let op_normal = HyperliquidWsOp::sign_cancel(
        &signer,
        Network::Mainnet,
        &CancelAction::new(vec![CancelWire { a: 110_002, o: 42 }]).unwrap(),
        SAMPLE_NONCE + 1,
        None,
        None,
    )
    .unwrap();
    let raw_normal = op_normal.encode_post(2).unwrap();
    let frame_normal: serde_json::Value = serde_json::from_str(&raw_normal).unwrap();
    assert!(
        frame_normal["request"]["payload"]["action"]
            .get("f")
            .is_none(),
        "f must be omitted from JSON wire payload when false"
    );
}
