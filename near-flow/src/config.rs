//! Static gas and size defaults.
//!
//! Every call and resume step is scheduled with a static minimum plus a
//! NEP-264 gas weight, so unused gas is shared out automatically. Finalizers
//! get a fixed reservation that is counted on every path.
//!
//! v0.1 has no gas lockfile yet (see the ADR's rollout); these constants are
//! the conservative defaults that the lockfile will later refine per step.

use near_sdk::Gas;

/// Static gas for an awaited call that did not set `.gas(..)`.
pub const DEFAULT_CALL_GAS: Gas = Gas::from_tgas(0);
/// Gas weight for an awaited call that did not set `.gas_weight(..)`.
pub const DEFAULT_CALL_WEIGHT: u64 = 1;

/// Static gas reserved for each resume step.
pub const RESUME_GAS: Gas = Gas::from_tgas(15);
/// Gas weight of each resume step.
pub const RESUME_WEIGHT: u64 = 1;

/// Static gas reserved for each finalizer. It must cover reading the step
/// outcome, compensating guards and scheduling the next step.
pub const FINALIZE_GAS: Gas = Gas::from_tgas(15);
/// Gas weight of each finalizer. Finalizers fund every later step, so they
/// get a larger share of unused gas than a single call or resume.
pub const FINALIZE_WEIGHT: u64 = 2;

/// Gas for the `__flow_reject` receipt, which only panics.
pub const REJECT_GAS: Gas = Gas::from_tgas(3);

/// Results longer than this are surfaced as [`crate::Unreadable::TooLong`]
/// instead of being read into memory.
pub const MAX_RESULT_LEN: usize = 64 * 1024;
