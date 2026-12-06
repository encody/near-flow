//! Static gas and size defaults.
//!
//! Every call and resume step is scheduled with a static minimum plus a
//! NEP-264 gas weight, so unused gas is shared out automatically. Finalizers
//! get a fixed reservation and no weight: each one stays pending until the
//! flow ends, holding exactly its reservation.
//!
//! These are the conservative bounds for receipts that the contract's
//! `flow-gas.lock` doesn't cover (see `cargo near-flow profile`). They, the
//! prices and the fees all come from one table, [`costs`], which
//! `near-flow-macros` plans with too.

use near_sdk::Gas;

/// near-flow's cost model, shared with its macros and profiler
/// (`near_flow_profile::costs`).
#[doc(hidden)]
pub mod costs {
    near_flow_macros::costs!();
}

pub(crate) use costs::fees;
pub use costs::prices;

/// Gas for the entry receipt (step 0) of an unprofiled flow, counted in its
/// budget.
pub const ENTRY_GAS: Gas = Gas::from_gas(costs::defaults::ENTRY);

/// Gas for one resume step's own work in an unprofiled flow. Its static
/// reservation adds the most expensive path after it.
pub const RESUME_GAS: Gas = Gas::from_gas(costs::defaults::RESUME);
/// Gas weight of each resume step. None: its static gas already covers the
/// rest of its path, so unused gas goes to the calls, including those built
/// with near-sdk's builder, whose only gas near-flow can add is that share.
pub const RESUME_WEIGHT: u64 = 0;
/// Gas weight of each resume step of an unprofiled flow (ADR 0007): its
/// static gas covers only the defaults, so it shares unused gas with the
/// calls, as a hand-written callback does.
pub const UNPROFILED_RESUME_WEIGHT: u64 = 1;

/// Static gas reserved for each finalizer of an unprofiled flow: reading the
/// step's outcome and releasing locks. The outermost finalizer also gets
/// `__flow_reject`'s static gas and the fees to create it, should the flow
/// fail.
pub const FINALIZE_GAS: Gas = Gas::from_gas(costs::defaults::FINALIZE);

/// Without a lockfile, `__flow_wrap`'s static gas; otherwise each contract's
/// `flow-gas.lock` has it profiled, like `__flow_reject`'s and `__flow_note`'s.
pub const WRAP_GAS: Gas = Gas::from_gas(costs::defaults::WRAP);

/// Without a lockfile, the `__flow_reject` receipt's, which only panics.
pub const REJECT_GAS: Gas = Gas::from_gas(costs::defaults::REJECT);

/// Without a lockfile, the `__flow_note` receipt's, which logs one line a step
/// learned after its code ran. Reserved on every path that ends a flow, in
/// every build, so that tracing never changes whether a flow fits.
pub const NOTE_GAS: Gas = Gas::from_gas(costs::defaults::NOTE);

/// The default cap on a continuation's encoding
/// (`#[flows(max_continuation_len = ..)]`). Every `.await` checks at compile
/// time that what it carries fits (ADR 0003); the budget charges what it
/// carries at its types' bounds, and this cap only for `#[flow(unbounded)]`
/// locals.
pub const MAX_CONTINUATION_LEN: usize = costs::defaults::MAX_CONTINUATION_LEN;

/// The default cap on a call's encoded arguments (`#[flows(max_args_len = ..)]`).
/// The budget charges it for calls whose argument types have no bound; a
/// call's `.max_args_len(..)` can only lower it. A call over it is never sent.
pub const MAX_ARGS_LEN: usize = costs::defaults::MAX_ARGS_LEN;

/// Default cap on the length of a call result. Longer results are
/// [`crate::Unreadable::TooLong`]. Override it per contract
/// (`#[flows(max_result_len = ..)]`), per interface method
/// (`#[max_result_len(..)]`) or per call (`.max_result_len(..)`). The budget
/// charges it for results whose type has no bound.
pub const MAX_RESULT_LEN: usize = costs::defaults::MAX_RESULT_LEN;
