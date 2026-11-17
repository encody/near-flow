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
//! #[near_flow::ext(json)]
//! trait FungibleToken {
//!     #[payable]
//!     fn ft_transfer(&mut self, receiver_id: AccountId, amount: U128, memo: Option<String>);
//! }
//!
//! #[near_flow::flows]
//! #[near]
//! impl Exchange {
//!     pub async fn withdraw(&mut self, token: AccountId, amount: U128) -> Result<U128, WithdrawError> {
//!         let user = env::predecessor_account_id();
//!         self.debit(&user, &token, amount.0)?;                    // the contract's own balance logic
//!
//!         let Ok(()) = FungibleToken::at(&token)
//!             .ft_transfer(user.clone(), amount, None)
//!             .deposit(ONE_YOCTO)
//!             .await                                               // receipt boundary; user, token, amount travel with the flow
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
mod locks;
#[cfg(not(target_arch = "wasm32"))]
mod tester;

pub use call::{
    Awaitable, Borsh, Call, CallDescriptor, CallResult, DecodeWith, Forwarded, Join, Json, Reverted,
    UnitCall, Unreadable, ValueCall,
};
pub use locks::{Locked, Locks};
#[cfg(not(target_arch = "wasm32"))]
pub use tester::{FlowRun, FlowTester, RunOutcome};

pub use near_flow_macros::{ext, flows};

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
        $crate::Join(($({
            #[allow(unused_imports)]
            use $crate::__private::{PickOther as _, PickUnit as _, PickValue as _};
            (&&&$crate::__private::Pick::new($call)).__flow_pick()
        },)+))
    };
}

/// Common imports for contracts that use flows.
pub mod prelude {
    pub use crate::{
        ext, flows, join, Call, CallResult, Join, Locked, Locks, Reverted, Unreadable, ONE_YOCTO,
    };
}

#[cfg(target_arch = "wasm32")]
mod reject_export {
    /// The single, contract-wide `__flow_reject` method.
    ///
    /// Finalizers schedule a call to it when a flow fails, so that the caller
    /// of the flow observes a failed receipt *after* the flow's own state
    /// changes (including any refund) have committed. It always panics.
    #[no_mangle]
    pub extern "C" fn __flow_reject() {
        use near_sdk::env;
        if env::predecessor_account_id() != env::current_account_id() {
            env::panic_str("Method __flow_reject is private");
        }
        let input = env::input().unwrap_or_default();
        let message = String::from_utf8_lossy(&input);
        env::panic_str(&message);
    }
}
