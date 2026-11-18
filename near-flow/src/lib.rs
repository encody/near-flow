//! # near-flow
//!
//! `async`/`.await` cross-contract calls for NEAR contracts written with
//! [`near-sdk`](https://docs.rs/near-sdk). See `docs/adr/0001-near-flow.md`
//! for the design.
//!
//! A flow is an `async fn` in an `impl` block annotated with
//! [`#[near_flow::flows]`](macro@flows) (placed *above* `#[near]`). Every
//! `.await` on a cross-contract call is a receipt boundary: the macro splits
//! the body into steps, serializes the locals that live across each `.await`
//! into the callback arguments, and generates `#[private]` resume and
//! finalize methods so that no callback has to be written by hand.
//!
//! ```ignore
//! #[near_flow::ext(ext_ft)]                                // wraps near-sdk's #[ext_contract(ext_ft)]
//! trait FungibleToken {
//!     fn ft_transfer(&mut self, receiver_id: AccountId, amount: U128, memo: Option<String>);
//!     fn ft_balance_of(&self, account_id: AccountId) -> U128;
//! }
//!
//! #[near_flow::flows]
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
//! ```

#[doc(hidden)]
pub mod __private;
mod call;
pub mod drain;
mod locks;
#[cfg(all(feature = "tester", not(target_arch = "wasm32")))]
mod tester;

pub use call::{
    join_at_most, Awaitable, Borsh, Call, CallConfig, CallResult, Configurable, DecodeWith, Forwarded, Join,
    JoinAtMost, Json, Prebuilt, PromiseExt, Raw, Reverted, Unreadable,
};
pub use locks::{Locked, Locks};
#[cfg(all(feature = "tester", not(target_arch = "wasm32")))]
pub use tester::{CallInfo, FlowRun, FlowTester, RunOutcome};

pub use near_flow_macros::{ext, flows};

/// The version of the encoding near-flow uses for continuations and its other
/// messages. Part of every flow's schema hash, so a near-flow upgrade that
/// changes it rejects continuations written before.
pub const FORMAT_VERSION: u32 = near_flow_macros::format_version!();

/// Gas, deposit and size defaults used by generated code.
pub mod config;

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
/// reserved gas is the larger of the profiled bound and the step's hints,
/// summed. The value must be a constant, and the statement must be written
/// directly in a flow's code (not in a nested block or a helper function),
/// where `#[flows]` counts it.
///
/// ```ignore
/// near_flow::gas_hint!(Gas::from_tgas(MAX_ITEMS * 2));
/// ```
#[macro_export]
macro_rules! gas_hint {
    ($gas:expr $(,)?) => {
        ::core::compile_error!(
            "near-flow: this `gas_hint!` isn't counted: write it as a statement directly in a flow's code, \
             outside nested blocks, where `#[flows]` sees it"
        );
    };
}

/// Reserves exactly this much gas for the current step's own receipt,
/// ignoring `flow-gas.lock` and any [`gas_hint!`]: for when the profiled bound
/// is wrong, or with `#[flows(gas = "manual")]`. Several overrides in one
/// step add up. The value must be a constant, written where [`gas_hint!`]
/// must be.
#[macro_export]
macro_rules! gas_override {
    ($gas:expr $(,)?) => {
        ::core::compile_error!(
            "near-flow: this `gas_override!` isn't counted: write it as a statement directly in a flow's code, \
             outside nested blocks, where `#[flows]` sees it"
        );
    };
}

/// A `gas_hint!` or `gas_override!` that `#[flows]` counted.
#[doc(hidden)]
#[macro_export]
macro_rules! __counted_gas {
    ($gas:expr) => {
        const _: $crate::__private::near_sdk::Gas = $gas;
    };
}

/// Common imports for contracts that use flows.
pub mod prelude {
    pub use crate::{
        ext, flows, join, join_at_most, Call, CallResult, Join, JoinAtMost, Locked, Locks, PromiseExt,
        Reverted, Unreadable, ONE_YOCTO,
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
    #[no_mangle]
    pub extern "C" fn __flow_reject() {
        require_private("__flow_reject");
        crate::__private::reject_now();
    }

    /// The single, contract-wide `__flow_note` method: logs a trace note a
    /// step learned after its own code ran, as this receipt's only line.
    #[no_mangle]
    pub extern "C" fn __flow_note() {
        require_private("__flow_note");
        crate::__private::note_now();
    }

    /// The single, contract-wide `__flow_wrap` method: follows a forwarded
    /// call and turns its result into a `FlowOutcome` for the finalizers.
    #[no_mangle]
    pub extern "C" fn __flow_wrap() {
        require_private("__flow_wrap");
        crate::__private::wrap();
    }
}
