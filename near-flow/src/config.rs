//! Static gas and size defaults.
//!
//! Every call and resume step is scheduled with a static minimum plus a
//! NEP-264 gas weight, so unused gas is shared out automatically. Finalizers
//! get a fixed reservation and no weight: each one stays pending until the
//! flow ends, holding exactly its reservation.
//!
//! These are the conservative bounds for receipts that the contract's
//! `flow-gas.lock` doesn't cover (see `cargo near-flow profile`).
//! `near-flow-macros` computes reservations and budgets with the same
//! figures; keep them in sync.

use near_sdk::Gas;

/// Gas for the entry receipt (step 0), counted in the flow's budget.
pub const ENTRY_GAS: Gas = Gas::from_tgas(10);

/// Gas for one resume step's own work: restoring captured locals, decoding
/// results up to their cap, the step's code and scheduling the next call.
/// Its static reservation adds the most expensive path after it.
pub const RESUME_GAS: Gas = Gas::from_tgas(10);
/// Gas weight of each resume step. Resume steps fund every later step, so
/// they get a larger share of unused gas than a single call.
pub const RESUME_WEIGHT: u64 = 2;

/// Static gas reserved for each finalizer: reading the step's outcome and
/// releasing locks. The outermost finalizer also gets [`REJECT_GAS`], to
/// schedule `__flow_reject` if the flow failed.
pub const FINALIZE_GAS: Gas = Gas::from_tgas(8);

/// Gas for `__flow_wrap`, which follows a forwarded call.
pub const WRAP_GAS: Gas = Gas::from_tgas(3);

/// Gas for the `__flow_reject` receipt, which only panics.
pub const REJECT_GAS: Gas = Gas::from_tgas(3);

/// Default cap on the length of a call result. Longer results are
/// [`crate::Unreadable::TooLong`]. Override it per contract
/// (`#[flows(max_result_len = ..)]`), per interface method
/// (`#[max_result_len(..)]`) or per call (`.max_result_len(..)`).
pub const MAX_RESULT_LEN: usize = 16 * 1024;
