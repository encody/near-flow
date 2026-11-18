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
/// Gas weight of each resume step. None: its static gas already covers the
/// rest of its path, so unused gas goes to the calls, including those built
/// with near-sdk's builder, whose only gas near-flow can add is that share.
pub const RESUME_WEIGHT: u64 = 0;

/// Static gas reserved for each finalizer: reading the step's outcome and
/// releasing locks. The outermost finalizer also gets [`REJECT_GAS`], to
/// schedule `__flow_reject` if the flow failed.
pub const FINALIZE_GAS: Gas = Gas::from_tgas(8);

/// Gas for `__flow_wrap`, which follows a forwarded call.
pub const WRAP_GAS: Gas = Gas::from_tgas(3);

/// Gas for the `__flow_reject` receipt, which only panics.
pub const REJECT_GAS: Gas = Gas::from_tgas(3);

/// Gas for the `__flow_note` receipt, which logs one trace line. Reserved in
/// every build's budget for flows with bounded loops, so that tracing never
/// changes whether a flow fits.
pub const NOTE_GAS: Gas = Gas::from_tgas(3);

/// The execution fee a receipt's creator prepays for each function-call
/// receipt it creates, on top of the static gas it attaches: receipt creation
/// (0.108 Tgas) and a function call (0.78 Tgas since protocol version 66), plus
/// 2.2 Mgas per argument byte, covered up to about 50 KB.
pub const RECEIPT_GAS: Gas = Gas::from_tgas(1);

/// Default cap on the length of a call result. Longer results are
/// [`crate::Unreadable::TooLong`]. Override it per contract
/// (`#[flows(max_result_len = ..)]`), per interface method
/// (`#[max_result_len(..)]`) or per call (`.max_result_len(..)`).
pub const MAX_RESULT_LEN: usize = 16 * 1024;
