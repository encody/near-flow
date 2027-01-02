//! # near-flow
//!
//! `async`/`.await` cross-contract calls for NEAR contracts written with
//! [`near-sdk`](https://docs.rs/near-sdk).
//!
//! A flow is an `async fn` in an `impl` block annotated with
//! [`#[near_flow::flow]`](macro@flow) (placed *above* `#[near]`). Every
//! `.await` on a cross-contract call is a receipt boundary: the macro splits
//! the body into steps, serializes the locals that live across each `.await`
//! into the callback arguments, and generates `#[private]` resume and
//! finalize methods so that no callback has to be written by hand. Methods
//! that aren't `async` stay plain near-sdk methods.
//!
//! ```toml
//! [dependencies]
//! near-sdk = "5.33"
//! near-flow = "0.1"
//!
//! [dev-dependencies]
//! near-flow = { version = "0.1", features = ["tester"] }
//! ```
//!
//! ```
//! use near_flow::prelude::*;
//! use near_sdk::{env, json_types::U128, near, AccountId};
//! # use near_sdk::PanicOnDefault;
//!
//! #[near_flow::ext(ext_ft)]                                // wraps near-sdk's #[ext_contract(ext_ft)]
//! pub trait FungibleToken {
//!     fn ft_transfer(&mut self, receiver_id: AccountId, amount: U128, memo: Option<BoundedString<256>>);
//!     fn ft_balance_of(&self, account_id: AccountId) -> U128;
//! }
//! # #[near(contract_state)]
//! # #[derive(PanicOnDefault)]
//! # pub struct Exchange {}
//! # #[near(serializers = [json])]
//! # #[derive(Debug)]
//! # pub enum WithdrawError { InsufficientBalance, TransferFailed }
//! # impl Exchange {
//! #     fn debit(&mut self, _: &AccountId, _: &AccountId, _: u128) -> Result<(), WithdrawError> { Ok(()) }
//! #     fn credit(&mut self, _: &AccountId, _: &AccountId, _: u128) {}
//! # }
//!
//! #[near_flow::flow]
//! #[near]
//! impl Exchange {
//!     pub async fn withdraw(&mut self, token: AccountId, amount: U128) -> Result<U128, WithdrawError> {
//!         let user = env::predecessor_account_id();
//!         self.debit(&user, &token, amount.0)?;                    // the contract's own balance logic
//!
//!         let Ok(_) = ext_ft::ext_awaitable(token.clone())         // typed sibling of near-sdk's ext()
//!             .ft_transfer(user.clone(), amount, None)             // pick the method
//!             .deposit(ONE_YOCTO)                                  // then configure the call
//!             .await                                               // receipt boundary; Ok(_): committed, return value ignored
//!         else {
//!             self.credit(&user, &token, amount.0);                // reverted: refund, in plain sight
//!             return Err(WithdrawError::TransferFailed);
//!         };
//!
//!         Ok(amount)                                               // the tokens left; the debit stands
//!     }
//! }
//! # fn main() {}
//! ```
//!
//! An awaited call resolves to a [`CallResult`]: `Err(Reverted)` if the
//! callee failed, and inside `Ok`, its result, or [`Unreadable`] if that
//! didn't decode. [`join!`] and [`join_all`] await calls in parallel, and
//! [`prelude`] has the names a contract usually needs.
//! [`near-flow-ext-nep`](https://docs.rs/near-flow-ext-nep) has interfaces
//! for NEAR's token and storage standards.
//!
//! ## Gas
//!
//! A flow starts only with the prepaid gas its most expensive path needs. The
//! macro plans that budget from the contract's `flow-gas.lock`, which
//! `cargo near-flow profile` writes by measuring the contract's sandbox tests
//! (see [`near-flow-profile`](https://docs.rs/near-flow-profile) and
//! [`cargo-near-flow`](https://crates.io/crates/cargo-near-flow)). A Wasm
//! build of a contract without one fails; `#[flow(unprofiled)]` opts a flow
//! out, and its steps share unused gas as hand-written callbacks do.
//!
//! ## Testing
//!
//! [`FlowTester`] (feature `tester`) runs a flow off-chain step by step,
//! letting a test choose each call's result, interleave other transactions
//! and panic a step, to check that every path leaves the contract's state
//! consistent.
//!
//! ## Features
//!
//! - `tester`: [`FlowTester`], for unit tests. Enable it in
//!   `[dev-dependencies]`.
//! - `trace`: one log line per generated receipt. Enable it only from a
//!   contract crate, never from a library.
//! - `profile`: what `cargo near-flow profile` builds contracts with: every
//!   receipt also logs a tag that near-flow-profile reads. Implies `trace`.
//!
//! ## More
//!
//! The [repository](https://github.com/encody/near-flow) has the
//! [guide](https://github.com/encody/near-flow/blob/main/docs/guide.md) (the
//! full API, and the rules a flow follows), the pages on
//! [gas](https://github.com/encody/near-flow/blob/main/docs/gas.md),
//! [upgrades](https://github.com/encody/near-flow/blob/main/docs/upgrades.md),
//! [testing](https://github.com/encody/near-flow/blob/main/docs/testing.md)
//! and [production](https://github.com/encody/near-flow/blob/main/docs/production.md),
//! example contracts, and the design decisions, in
//! [`docs/adr`](https://github.com/encody/near-flow/tree/main/docs/adr).

#![warn(missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]

#[doc(hidden)]
pub mod __private;
mod call;
pub mod drain;
#[cfg(all(feature = "tester", not(target_arch = "wasm32")))]
mod tester;

pub use call::{
    Awaitable, Borsh, Call, CallResult, Configurable, DecodeWith, Forwarded, Join, JoinAll, Json, Prebuilt,
    PromiseExt, Raw, Reverted, Unreadable, join_all,
};
#[cfg(all(feature = "tester", not(target_arch = "wasm32")))]
pub use tester::{CallInfo, FlowRun, FlowTester, RunOutcome};

pub use near_flow_macros::{ext, flow};

#[doc(hidden)]
pub use borsh_bounded;
/// Types with a maximum Borsh size, which locals carried across an `.await`
/// need ([ADR 0003](https://github.com/encody/near-flow/blob/main/docs/adr/0003-bounded-carried-locals.md)), and a maximum JSON length, which keeps the budget for a
/// call's arguments and result to their bound. [`layout`] builds a
/// hand-written `MaxBorshSize` impl's `BORSH_LAYOUT` ([ADR 0006](https://github.com/encody/near-flow/blob/main/docs/adr/0006-carried-values-carry-their-layout.md)).
pub use borsh_bounded::{
    BoundedBTreeMap, BoundedBTreeSet, BoundedString, BoundedVec, MaxBorshSize, MaxJsonLen, TooLong, layout,
};

/// The version of the encoding near-flow uses for continuations and its other
/// messages. Part of every flow's schema hash, so a near-flow upgrade that
/// changes it rejects continuations written before.
pub const FORMAT_VERSION: u32 = near_flow_macros::format_version!();

/// Gas, deposit and size defaults used by generated code.
pub mod config;

#[cfg(not(target_arch = "wasm32"))]
pub mod budget;

pub use __private::RawResult;

/// One yoctoNEAR, the deposit that NEP-141 `ft_transfer` requires.
pub const ONE_YOCTO: near_sdk::NearToken = near_sdk::NearToken::from_yoctonear(1);

/// Await several calls in parallel: `join!(a, b).await` resumes with a tuple
/// of the per-call results, in order (each as `.await` on that call alone
/// would give).
///
/// NEAR runs the continuation only once every joined receipt has resolved, so
/// there is no `select!`.
#[macro_export]
macro_rules! join {
    ($($call:expr),+ $(,)?) => {
        $crate::Join(($($call,)+))
    };
}

/// The least gas the current step's own receipt needs, for work profiling
/// can't see the worst case of (a loop over stored data, say). A floor: the
/// step's floors add up, and `cargo near-flow profile` records the larger of
/// them and the gas the receipt used. Any expression, anywhere in the step's
/// code (helpers too). Outside flow code it does nothing, so a plain method
/// two flows share may hold one; written in an unprofiled flow, whose steps
/// share unused gas instead, it is a compile error.
///
/// ```
/// # use near_flow::prelude::*;
/// # use near_sdk::{near, AccountId, Gas, PanicOnDefault};
/// # #[near_flow::ext(ext_svc)]
/// # pub trait Svc {
/// #     fn get(&self) -> u64;
/// # }
/// # #[near(contract_state)]
/// # #[derive(PanicOnDefault)]
/// # pub struct C { items: Vec<u64> }
/// # #[near_flow::flow]
/// # #[near]
/// # impl C {
/// # pub async fn f(&mut self, svc: AccountId) {
/// near_flow::reserve_gas!(Gas::from_tgas(self.items.len() as u64 * 2));
/// # let _ = ext_svc::ext_awaitable(svc).get().await;
/// # }
/// # }
/// # fn main() {}
/// ```
#[macro_export]
macro_rules! reserve_gas {
    ($gas:expr $(,)?) => {
        // Only profiling reads it: in other builds, `$gas` isn't evaluated.
        if $crate::__private::records_step_setting() {
            $crate::__private::step_reserve_gas($gas)
        }
    };
}

/// Reserves exactly this much gas for the current step's own receipt,
/// whatever it used and whatever [`reserve_gas!`]s say: for when the profiled
/// bound is wrong. The last one in a step wins. Recorded by
/// `cargo near-flow profile`, as [`reserve_gas!`] is, and checked as it is.
#[macro_export]
macro_rules! exact_gas {
    ($gas:expr $(,)?) => {
        // Only profiling reads it: in other builds, `$gas` isn't evaluated.
        if $crate::__private::records_step_setting() {
            $crate::__private::step_exact_gas($gas)
        }
    };
}

/// Common imports for contracts that use flows.
pub mod prelude {
    pub use crate::{
        BoundedBTreeMap, BoundedBTreeSet, BoundedString, BoundedVec, Call, CallResult, Join, JoinAll,
        MaxBorshSize, MaxJsonLen, ONE_YOCTO, PromiseExt, Reverted, Unreadable, ext, flow, join, join_all,
    };
}

#[cfg(target_arch = "wasm32")]
mod exports {
    use near_sdk::env;

    fn require_private(method: &str) {
        if env::predecessor_account_id() != env::current_account_id() {
            env::panic_str(&format!("Method {method} is private"));
        }
    }

    /// The single, contract-wide `__flow_reject` method.
    ///
    /// The outermost finalizer schedules it when a flow fails, so that the
    /// caller observes a failed receipt *after* the flow's own state changes
    /// (including any refund) have committed. It always panics.
    #[unsafe(no_mangle)]
    pub extern "C" fn __flow_reject() {
        require_private("__flow_reject");
        crate::__private::reject_now();
    }

    /// The single, contract-wide `__flow_note` method: logs a trace note a
    /// step learned after its own code ran, as this receipt's only line.
    #[unsafe(no_mangle)]
    pub extern "C" fn __flow_note() {
        require_private("__flow_note");
        crate::__private::note_now();
    }

    /// The single, contract-wide `__flow_wrap` method: follows a forwarded
    /// call and turns its result into a `FlowOutcome` for the finalizers.
    #[unsafe(no_mangle)]
    pub extern "C" fn __flow_wrap() {
        require_private("__flow_wrap");
        crate::__private::wrap();
    }
}

/// Locals carried across an `.await` need a maximum Borsh size: a `String`
/// doesn't compile,
///
/// ```compile_fail,E0277
/// use near_flow::prelude::*;
/// use near_sdk::{near, AccountId, PanicOnDefault};
///
/// #[near_flow::ext(ext_svc)]
/// pub trait Svc {
///     fn get(&self) -> u64;
/// }
///
/// #[near(contract_state)]
/// #[derive(PanicOnDefault)]
/// pub struct C {}
///
/// #[near_flow::flow(unprofiled)]
/// #[near]
/// impl C {
///     pub async fn f(&mut self, svc: AccountId, note: String) -> String {
///         let _ = ext_svc::ext_awaitable(svc).get().reserve_gas(near_sdk::Gas::from_tgas(5)).await;
///         note
///     }
/// }
/// # fn main() {}
/// ```
///
/// while a bounded type, or the explicit opt-out, does:
///
/// ```
/// use near_flow::prelude::*;
/// use near_sdk::{near, AccountId, PanicOnDefault};
///
/// #[near_flow::ext(ext_svc)]
/// pub trait Svc {
///     fn get(&self) -> u64;
/// }
///
/// #[near(contract_state)]
/// #[derive(PanicOnDefault)]
/// pub struct C {}
///
/// #[near_flow::flow(unprofiled)]
/// #[near]
/// impl C {
///     pub async fn f(&mut self, svc: AccountId, note: BoundedString<32>, #[flow(unbounded)] other: String) -> String {
///         let _ = ext_svc::ext_awaitable(svc).get().reserve_gas(near_sdk::Gas::from_tgas(5)).await;
///         format!("{note}{other}")
///     }
/// }
/// # fn main() {}
/// ```
/// and a bound larger than the continuation's cap doesn't compile either:
///
/// ```compile_fail,E0080
/// use near_flow::prelude::*;
/// use near_sdk::{near, AccountId, PanicOnDefault};
///
/// #[near_flow::ext(ext_svc)]
/// pub trait Svc {
///     fn get(&self) -> u64;
/// }
///
/// #[near(contract_state)]
/// #[derive(PanicOnDefault)]
/// pub struct C {}
///
/// #[near_flow::flow(unprofiled)]
/// #[near]
/// impl C {
///     pub async fn f(&mut self, svc: AccountId, big: BoundedVec<u8, 20000>) -> u64 {
///         let _ = ext_svc::ext_awaitable(svc).get().reserve_gas(near_sdk::Gas::from_tgas(5)).await;
///         big.len() as u64
///     }
/// }
/// // The check runs where the flow is compiled for use, as every contract's
/// // exported methods are.
/// fn main() { let _: fn(&mut C, _, _) -> _ = C::f; }
/// ```
#[doc(hidden)]
pub mod carried_locals_need_a_bound {}
