//! The signer's JSON, as its contract's types write it, and a flow that
//! signs.

// No `flow-gas.lock` here, so every flow warns of its gaps.
#![allow(deprecated)]

use near_flow::FlowTester;
use near_flow_mpc_signer::{self as mpc, ext_mpc_signer, Payload, SignRequest, SignatureResponse};
use near_sdk::serde::{de::DeserializeOwned, Serialize};
use near_sdk::serde_json::{self, json, Value};
use near_sdk::test_utils::VMContextBuilder;
use near_sdk::{near, testing_env, AccountId, PanicOnDefault};

fn round_trips<T: Serialize + DeserializeOwned>(json: Value) -> T {
    let value: T = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(serde_json::to_value(&value).unwrap(), json);
    value
}

#[test]
fn every_method_is_bounded() {
    for (name, b) in [
        ("sign", ext_mpc_signer::__flow_bounds::sign()),
        ("public_key", ext_mpc_signer::__flow_bounds::public_key()),
        ("derived_public_key", ext_mpc_signer::__flow_bounds::derived_public_key()),
    ] {
        assert!(b.args.is_some() && b.result.is_some(), "{name}");
    }
}

#[test]
fn a_request_is_what_the_contract_reads() {
    let request = SignRequest {
        path: "ethereum-1".try_into().unwrap(),
        payload: Payload::ecdsa([7; 32]),
        domain_id: 0,
    };
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        json!({ "path": "ethereum-1", "payload_v2": { "Ecdsa": "07".repeat(32) }, "domain_id": 0 })
    );
    assert_eq!(serde_json::to_value(Payload::eddsa(b"hi").unwrap()).unwrap(), json!({ "Eddsa": "6869" }));
    assert!(Payload::eddsa(&[0; mpc::EDDSA_PAYLOAD_LEN + 1]).is_err());
}

#[test]
fn signatures_decode() {
    let ecdsa: SignatureResponse = round_trips(json!({
        "scheme": "Secp256k1",
        "big_r": { "affine_point": format!("02{}", "ab".repeat(32)) },
        "s": { "scalar": "cd".repeat(32) },
        "recovery_id": 1,
    }));
    let SignatureResponse::Secp256k1 { big_r, s, recovery_id } = ecdsa else { panic!("{ecdsa:?}") };
    let point = big_r.bytes().unwrap();
    assert_eq!((point[0], point[32], s.bytes().unwrap(), recovery_id), (2, 0xab, [0xcd; 32], 1));

    let eddsa: SignatureResponse = round_trips(json!({ "scheme": "Ed25519", "signature": vec![9u8; 64] }));
    assert!(matches!(eddsa, SignatureResponse::Ed25519 { signature } if signature.len() == 64));
}

#[test]
fn bounds_hold_for_the_longest_values() {
    use near_flow::MaxJsonLen;
    let request = SignRequest {
        path: "\"".repeat(mpc::PATH_LEN).try_into().unwrap(),
        payload: Payload::eddsa(&[0xff; mpc::EDDSA_PAYLOAD_LEN]).unwrap(),
        domain_id: u64::MAX,
    };
    assert!(serde_json::to_vec(&request).unwrap().len() <= SignRequest::MAX_JSON_LEN);
    let signature = SignatureResponse::Ed25519 { signature: vec![255; 64].try_into().unwrap() };
    assert!(serde_json::to_vec(&signature).unwrap().len() <= SignatureResponse::MAX_JSON_LEN);
}

#[near(contract_state)]
#[derive(PanicOnDefault)]
pub struct Wallet {}

#[near_flow::flow]
#[near]
impl Wallet {
    #[init]
    pub fn new() -> Self {
        Self {}
    }

    /// Signs `hash` with this account's key at `path`; its `s`, or `None`
    /// if the signer failed.
    pub async fn sign_hash(&mut self, signer: AccountId, hash: [u8; 32]) -> Option<mpc::Scalar> {
        let request = SignRequest {
            path: "ethereum-1".try_into().unwrap(),
            payload: Payload::ecdsa(hash),
            domain_id: 0,
        };
        let Ok(Ok(SignatureResponse::Secp256k1 { s, .. })) = ext_mpc_signer::ext_awaitable(signer)
            .sign(request)
            .deposit(mpc::SIGN_DEPOSIT)
            .gas_hint(mpc::SIGN_GAS)
            .await
        else {
            return None;
        };
        Some(s)
    }
}

#[test]
fn a_flow_signs() {
    testing_env!(VMContextBuilder::new().current_account_id("wallet.near".parse().unwrap()).build());
    let mut t = FlowTester::new(Wallet::new());
    let run = t.start(|c| c.sign_hash("v1.signer".parse().unwrap(), [1; 32]));
    let call = &run.pending_calls()[0];
    assert_eq!((call.method.as_str(), call.deposit), ("sign", 1));
    assert!(call.static_gas >= mpc::SIGN_GAS.as_gas(), "the hint reserves what `sign` requires");
    assert_eq!(call.args_json()["request"]["payload_v2"], json!({ "Ecdsa": "01".repeat(32) }));
    run.resolve(
        0,
        Ok(json!({
            "scheme": "Secp256k1",
            "big_r": { "affine_point": format!("03{}", "00".repeat(32)) },
            "s": { "scalar": "ee".repeat(32) },
            "recovery_id": 0,
        })),
    );
    t.settle();
    assert_eq!(run.result::<Option<mpc::Scalar>>().unwrap().unwrap().bytes(), Some([0xee; 32]));

    // A timed-out request fails the call: the flow sees it reverted.
    let run = t.start(|c| c.sign_hash("v1.signer".parse().unwrap(), [1; 32]));
    run.revert(0);
    t.settle();
    assert_eq!(run.result::<Option<mpc::Scalar>>().unwrap(), None);
}
