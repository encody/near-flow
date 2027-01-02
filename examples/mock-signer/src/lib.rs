//! A stand-in for NEAR's MPC signer (`v1.signer`), for sandbox tests. Like
//! the real one, `sign` checks its deposit and gas and answers through
//! yield/resume: the request waits until someone calls `respond`, here the
//! test, standing in for the MPC network, or until it times out.

use near_sdk::serde_json::Value;
use near_sdk::{
    Gas, GasWeight, NearToken, PanicOnDefault, Promise, PromiseError, YieldId, env, near, require,
};

#[near(contract_state)]
#[derive(PanicOnDefault)]
pub struct MockSigner {
    /// Requests waiting for a signature, oldest first.
    pending: Vec<YieldId>,
}

#[near]
impl MockSigner {
    #[init]
    pub fn new() -> Self {
        Self { pending: Vec::new() }
    }

    /// As `v1.signer`'s `sign`: needs 1 yoctoNEAR and 15 Tgas, and resolves
    /// to the signature `respond` gives it.
    #[payable]
    pub fn sign(&mut self, request: Value) -> Promise {
        require!(
            env::attached_deposit() >= NearToken::from_yoctonear(1),
            "Attached deposit is lower than required"
        );
        require!(env::prepaid_gas() >= Gas::from_tgas(15), "Provided gas is lower than required");
        require!(request.get("payload_v2").is_some(), "the request has no `payload_v2`");
        let (promise, id) = Promise::new_yield("on_signed", Vec::new(), Gas::from_tgas(5), GasWeight(0));
        self.pending.push(id);
        promise
    }

    /// How many requests wait for a signature.
    pub fn pending(&self) -> u32 {
        self.pending.len() as u32
    }

    /// Answers the oldest request with `signature`.
    pub fn respond(&mut self, signature: Value) {
        require!(!self.pending.is_empty(), "no request is waiting");
        let id = self.pending.remove(0);
        id.resume(signature.to_string()).unwrap_or_else(|_| env::panic_str("the request is gone"));
    }

    /// The yielded callback: the signature, or the real signer's timeout
    /// error.
    #[private]
    pub fn on_signed(#[callback_result] signature: Result<Value, PromiseError>) -> Value {
        signature.unwrap_or_else(|_| env::panic_str("Request has timed out."))
    }
}
