//! Gas weights, and near-flow's cost model.
//!
//! Every call and resume step is scheduled with a static minimum plus a
//! NEP-264 gas weight, so unused gas is shared out automatically. Finalizers
//! get a fixed reservation and no weight: each one stays pending until the
//! flow ends, holding exactly its reservation.
//!
//! The static gas of receipts the contract's `flow-gas.lock` doesn't cover
//! (see `cargo near-flow profile`), the default size caps, the prices and the
//! fees all come from one table, [`costs`](crate::config::costs), which `near-flow-macros` plans
//! with too.

/// near-flow's cost model, shared with its macros and profiler
/// (`near_flow_profile::costs`).
#[doc(hidden)]
pub mod costs {
    near_flow_macros::costs!();
}

pub(crate) use costs::fees;
pub use costs::prices;

/// Gas weight of each resume step. None: its static gas already covers the
/// rest of its path, so unused gas goes to the calls, including those built
/// with near-sdk's builder, whose only gas near-flow can add is that share.
pub const RESUME_WEIGHT: u64 = 0;
/// Gas weight of each resume step of an unprofiled flow (ADR 0007): its
/// static gas covers only the defaults, so it shares unused gas with the
/// calls, as a hand-written callback does.
pub const UNPROFILED_RESUME_WEIGHT: u64 = 1;
