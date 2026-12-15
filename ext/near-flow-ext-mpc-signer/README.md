# near-flow-ext-mpc-signer

A [near-flow](https://crates.io/crates/near-flow) interface for NEAR's MPC signer (chain
signatures): `v1.signer` on mainnet, `v1.signer-prod.testnet` on testnet. The signer has no NEP,
so this crate follows [its contract's source](https://github.com/near/mpc) and is versioned on its
own.

```rust,ignore
use near_flow_ext_mpc_signer::{self as mpc, ext_mpc_signer, Payload, SignRequest, SignatureResponse};

let request = SignRequest { path: "ethereum-1".try_into().unwrap(), payload: Payload::ecdsa(hash), domain_id: 0 };
let Ok(Ok(SignatureResponse::Secp256k1 { big_r, s, recovery_id })) = ext_mpc_signer::ext_awaitable(signer)
    .sign(request)
    .deposit(mpc::SIGN_DEPOSIT)
    .await
else {
    /* compensate */
};
```
