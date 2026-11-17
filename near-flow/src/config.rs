//! Static gas and size defaults.
//!
//! Every call and resume step is scheduled with a static minimum plus a
//! NEP-264 gas weight, so unused gas is shared out automatically. Finalizers
//! get a fixed reservation and no weight: each one stays pending until the
//! flow ends, holding exactly its reservation.
//!
//! v0.1 has no gas lockfile yet (see the ADR's rollout); these constants are
//! the conservative defaults that the lockfile will later refine per step.
//! `near-flow-macros` uses the same figures for its compile-time check that a
//! flow fits under the 300 Tgas cap; keep them in sync.

use near_sdk::Gas;

/// Static gas reserved for each resume step. It covers restoring captured
/// locals, decoding results up to their cap, the step's own code and
/// scheduling the next call.
pub const RESUME_GAS: Gas = Gas::from_tgas(10);
/// Gas weight of each resume step. Resume steps fund every later step, so
/// they get a larger share of unused gas than a single call.
pub const RESUME_WEIGHT: u64 = 2;

/// Static gas reserved for each finalizer: reading the step's outcome,
/// releasing locks, and scheduling `__flow_reject` if the flow failed.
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
