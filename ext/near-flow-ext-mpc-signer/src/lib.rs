//! A `#[near_flow::ext]` interface for the MPC signer: chain signatures, signed by NEAR's MPC network
//! (`v1.signer` on mainnet, `v1.signer-prod.testnet` on testnet). It has no
//! NEP, so this follows the contract's source,
//! <https://github.com/near/mpc> (`crates/contract/src/api`).
//!
//! ```
//! # use near_flow::prelude::*;
//! # use near_sdk::{near, AccountId, PanicOnDefault};
//! # #[near(contract_state)]
//! # #[derive(PanicOnDefault)]
//! # pub struct C {}
//! # #[near_flow::flow(unprofiled)]
//! # #[near]
//! # impl C {
//! # pub async fn sign(&mut self, signer: AccountId, hash: [u8; 32]) {
//! use near_flow_ext_mpc_signer::{self as mpc, ext_mpc_signer, Payload, SignRequest, SignatureResponse};
//!
//! let request = SignRequest { path: "ethereum-1".try_into().unwrap(), payload: Payload::ecdsa(hash), domain_id: 0 };
//! let Ok(Ok(SignatureResponse::Secp256k1 { big_r, s, recovery_id })) = ext_mpc_signer::ext_awaitable(signer)
//!     .sign(request)
//!     .deposit(mpc::SIGN_DEPOSIT)
//!     .await
//! else {
//!     /* compensate */
//!     return;
//! };
//! # let _ = (big_r, s, recovery_id);
//! # }
//! # }
//! # fn main() {}
//! ```
//!
//! `sign` answers through yield/resume: the result arrives once the network
//! has signed, some blocks later, or the call fails with "Request has timed
//! out." if it doesn't. A flow simply awaits it.
//!
//! **Bounds.** Like `near-flow-ext-nep`, every argument and result is
//! bounded, so a flow's budget charges them at their bounds.
//!
//! **Gas.** `sign` refuses a call with less than 15 Tgas attached, which is
//! more than it uses before it yields, so profiling alone would plan too
//! little. The interface declares it as `sign`'s `reserve_gas`, so every call
//! reserves at least that without a setting at the call site.

#![warn(missing_docs)]

use near_flow::{BoundedString, BoundedVec, MaxBorshSize, MaxJsonLen, TooLong};
use near_sdk::{AccountId, Gas, NearToken, near};

/// The deposit `sign` needs; more is refunded.
pub const SIGN_DEPOSIT: NearToken = NearToken::from_yoctonear(1);

/// The longest message an EdDSA payload signs, in bytes.
pub const EDDSA_PAYLOAD_LEN: usize = 1232;

/// Which of the network's keys signs, as the contract's domain registry
/// numbers them (`0` is the original secp256k1 key).
pub type DomainId = u64;

/// The longest derivation path here, in bytes.
pub const PATH_LEN: usize = 256;

/// A derivation path: with the calling account, it picks the derived key
/// that signs.
pub type Path = BoundedString<PATH_LEN>;

/// A public key: `"secp256k1:<base58>"` (64 bytes, without the `0x04`
/// prefix), `"ed25519:<base58>"` or `"bls12381g2:<base58>"`.
pub type PublicKey = BoundedString<160>;

/// What to sign: a 32-byte hash for ECDSA, or a message for EdDSA. Hex in
/// JSON.
#[near(serializers = [json, borsh])]
#[derive(Clone, Debug, PartialEq, Eq, MaxJsonLen, MaxBorshSize)]
pub enum Payload {
    /// A 32-byte hash, for an ECDSA domain.
    Ecdsa(BoundedString<64>),
    /// A message, for an EdDSA domain.
    Eddsa(BoundedString<{ 2 * EDDSA_PAYLOAD_LEN }>),
}

impl Payload {
    /// A 32-byte hash, to sign with an ECDSA domain.
    pub fn ecdsa(hash: [u8; 32]) -> Self {
        Payload::Ecdsa(hex(&hash).try_into().expect("64 hex digits"))
    }

    /// A message of at most [`EDDSA_PAYLOAD_LEN`] bytes, to sign with an
    /// EdDSA domain.
    pub fn eddsa(message: &[u8]) -> Result<Self, TooLong> {
        Ok(Payload::Eddsa(hex(message).try_into()?))
    }
}

/// `sign`'s argument.
#[near(serializers = [json, borsh])]
#[derive(Clone, Debug, PartialEq, Eq, MaxJsonLen, MaxBorshSize)]
pub struct SignRequest {
    /// The derivation path.
    pub path: Path,
    /// What to sign.
    #[serde(rename = "payload_v2")]
    pub payload: Payload,
    /// Which of the network's keys signs.
    pub domain_id: DomainId,
}

/// A signature, by scheme.
#[near(serializers = [json, borsh])]
#[serde(tag = "scheme")]
#[derive(Clone, Debug, PartialEq, Eq, MaxJsonLen, MaxBorshSize)]
pub enum SignatureResponse {
    /// An ECDSA signature over secp256k1.
    Secp256k1 {
        /// The signature's `R` point.
        big_r: AffinePoint,
        /// The signature's `s`.
        s: Scalar,
        /// Which of the candidate public keys signed.
        recovery_id: u8,
    },
    /// An Ed25519 signature.
    Ed25519 {
        /// The signature's 64 bytes.
        signature: BoundedVec<u8, 64>,
    },
}

/// A compressed secp256k1 point, in hex.
#[near(serializers = [json, borsh])]
#[derive(Clone, Debug, PartialEq, Eq, MaxJsonLen, MaxBorshSize)]
pub struct AffinePoint {
    /// The point, in hex.
    pub affine_point: BoundedString<66>,
}

impl AffinePoint {
    /// Its 33 bytes, or `None` if they aren't hex.
    pub fn bytes(&self) -> Option<[u8; 33]> {
        unhex(&self.affine_point)
    }
}

/// A secp256k1 scalar, in hex.
#[near(serializers = [json, borsh])]
#[derive(Clone, Debug, PartialEq, Eq, MaxJsonLen, MaxBorshSize)]
pub struct Scalar {
    /// The scalar, in hex.
    pub scalar: BoundedString<64>,
}

impl Scalar {
    /// Its 32 bytes, or `None` if they aren't hex.
    pub fn bytes(&self) -> Option<[u8; 32]> {
        unhex(&self.scalar)
    }
}

/// The MPC signer contract (chain signatures).
#[near_flow::ext(ext_mpc_signer)]
pub trait MpcSigner {
    /// Needs [`SIGN_DEPOSIT`]. Signs `request`'s payload with the key
    /// derived from the caller, `request.path` and `request.domain_id`.
    ///
    /// The floor is the least gas `sign` accepts (the contract's
    /// `sign_call_gas_attachment_requirement_tera_gas` default).
    #[reserve_gas(Gas::from_tgas(15))]
    fn sign(&mut self, request: SignRequest) -> SignatureResponse;

    /// The network's key for `domain_id` (`0` if `None`).
    fn public_key(&self, domain_id: Option<DomainId>) -> PublicKey;

    /// The key `predecessor` (the caller if `None`) signs with at `path`.
    fn derived_public_key(
        &self,
        path: Path,
        predecessor: Option<AccountId>,
        domain_id: Option<DomainId>,
    ) -> PublicKey;
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex<const N: usize>(s: &str) -> Option<[u8; N]> {
    let (pairs, []) = s.as_bytes().as_chunks::<2>() else { return None };
    if pairs.len() != N {
        return None;
    }
    let mut out = [0u8; N];
    for (o, pair) in out.iter_mut().zip(pairs) {
        *o = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(out)
}
