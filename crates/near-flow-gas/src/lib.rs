//! near-flow's gas cost model, and the format of a flow's budget breakdown.
//!
//! One source for the crates that plan, charge and measure gas: the
//! `#[flow]` macro plans budgets with [`costs`], the runtime charges with
//! them, and `cargo near-flow profile` checks them against the network's
//! fees. near-flow records a [`budget::Budget`] in native builds, and
//! `cargo near-flow budget` reads it.

#![warn(missing_docs)]

/// A flow's budget breakdown, as near-flow records it in native builds
/// (`near_flow::budget`) and `cargo near-flow budget` reads it.
pub mod budget;
/// near-flow's cost model: protocol fees, calibrated prices and the
/// defaults unprofiled flows get. The one table the planner, the runtime,
/// the profiler's fee check and the calibration test all read.
pub mod costs;
