//! Procedural macros for `near-flow`. Use them through the `near-flow` crate.

mod analysis;
mod call_sites;
mod ext;
mod flows;
mod gas;
mod lower;

use proc_macro::TokenStream;

/// Turns every `async fn` in a `#[near]` impl block into a flow.
///
/// Must sit **above** `#[near]`: it rewrites each `async fn` into ordinary
/// methods (the public entry method plus `#[private]` `__flow_<name>_resume`
/// and `__flow_<name>_finalize`), which `#[near]` then exports as usual.
/// Methods that are not `async` are left untouched.
///
/// Arguments, all optional, each at most once:
///
/// - `max_result_len = <bytes>`, `max_args_len = <bytes>`,
///   `max_continuation_len = <bytes>` (default 16, 64 and 16 KiB): the size
///   caps (ADR 0002, C). The budget charges each size at its type's bound,
///   or at its cap when the type has none: a call's result (also the flow's
///   own) and arguments (also the flow's parameters), and what an `.await`
///   carries with `#[flow(unbounded)]` locals. Each charge is a ceiling: a
///   longer result is `Unreadable::TooLong`, and longer arguments or
///   continuation fail the flow. A call can lower its result's cap
///   (`.max_result_len(..)`); an interface method's `#[max_result_len(N)]`
///   sets it for that method.
/// - `state_headroom = <percent>` (default 25): how much the contract's
///   state may grow while a flow is in flight, which the budget charges
///   every receipt that loads it for.
/// - `warn_prepaid_gas_above = <Gas>`: a flow that needs more prepaid gas
///   than this gets a compile warning (default `Gas::from_tgas(500)`). A
///   `Gas` expression the compiler evaluates, such as `Gas::from_tgas(300)`
///   or a named constant.
/// - `report_gas_above_percent = <1..=100>`: a resume receipt or finalizer
///   whose own code uses more than this percentage of what its reservation
///   left it is reported in production (default 90).
/// - `unprofiled`: every flow is unprofiled, as with
///   `#[flow(unprofiled)]` below, and the contract needs no `flow-gas.lock`.
/// - `schema_version = <n>` (a `u32`): adding or changing it makes every
///   continuation this impl block's flows wrote before fail instead of
///   resuming. Bump it when a change outside the flows makes those
///   continuations unsafe and the contract may be deployed without
///   `near_flow::drain::assert_drained()` (see `near_flow::drain`). It
///   applies to this impl block only: a contract with several `#[flow]`
///   blocks bumps each block whose flows the change affects.
/// - `trace_labels = <n>`, `trace_notes = <n>` (`u8`s, default 8 and 4): the
///   most call labels and notes a continuation carries for traces; they
///   count towards its size bound (ADR 0003).
///
/// `schema_version`, `trace_labels` and `trace_notes` are part of each
/// flow's schema hash, so changing one rejects in-flight continuations the
/// same way; their order and how a number is written don't count. The
/// others only plan gas and sizes, which a continuation carries.
///
/// A flow may carry `#[flow(unprofiled)]` or `#[flow(unprofiled,
/// min_prepaid_gas = Gas::from_tgas(200))]` (ADR 0007): it needs no `flow-gas.lock` bounds. Its receipts
/// get near-flow's defaults (`near_flow::config::costs::defaults`), its calls the gas their own settings
/// ask for, and its resume steps share unused gas with the calls, as a
/// hand-written callback does. Finalizers keep their fixed reservations, so
/// a failure is always reported, but a resume step may run out of gas: its
/// changes revert and the flow fails, after the calls before it committed,
/// without running the compensation written in that step.
/// `min_prepaid_gas`, a `Gas` expression the compiler evaluates (a named
/// constant works), raises the prepaid gas the entry checks for: a floor the
/// flow may spend past, not a cap.
///
/// A local carried across an `.await` must have a bounded encoded size
/// (ADR 0003). `#[flow(unbounded)]` on a parameter or `let` carries it
/// without one, at the risk of a continuation over the size cap.
#[proc_macro_attribute]
pub fn flow(attr: TokenStream, item: TokenStream) -> TokenStream {
    flows::expand(attr.into(), item.into()).unwrap_or_else(syn::Error::into_compile_error).into()
}

/// Replaces near-sdk's `#[ext_contract(ext_ft)]` on a trait and expands to
/// it, adding a typed builder.
///
/// `#[near_flow::ext(ext_ft)]` emits near-sdk's `#[ext_contract]` under a
/// private module name, and a module `ext_ft` that re-exports near-sdk's
/// `ext()`, `ext_on()` and builder unchanged, plus `ext_awaitable(account)`:
/// the same methods returning a typed `near_flow::Call<R>` instead of a
/// `Promise`. Results decode as JSON unless the method carries
/// `#[result_serializer(borsh)]`; `#[max_result_len(N)]` on a method sets its
/// result length cap, in place of the contract's. `#[reserve_gas(expr)]` on a
/// method, any `Gas` expression, starts each of its calls with that
/// `.reserve_gas(expr)`: for a callee that needs more gas than it uses.
/// `#[exact_gas(expr)]` instead starts them with `.exact_gas(expr)`: for a
/// callee the caller chooses, such as a receiver hook, whose gas its caller
/// supplies (`Gas::from_gas(0)`, with the call's weight share of unused gas).
#[proc_macro_attribute]
pub fn ext(attr: TokenStream, item: TokenStream) -> TokenStream {
    ext::expand(attr.into(), item.into()).unwrap_or_else(syn::Error::into_compile_error).into()
}

/// Bumped whenever a message near-flow encodes (continuations, finalizer and
/// wrapper arguments, outcomes, the drain's records) changes layout or bounds; part of every
/// schema hash, and checked by near-flow's golden test.
const FORMAT_VERSION: u32 = 5;

#[doc(hidden)]
#[proc_macro]
pub fn format_version(_: TokenStream) -> TokenStream {
    quote::quote!(#FORMAT_VERSION).into()
}

/// near-flow's cost model, `near_flow_profile::costs`, as items: one source
/// for the planner, the runtime and the profiler.
#[doc(hidden)]
#[proc_macro]
pub fn costs(_: TokenStream) -> TokenStream {
    near_flow_profile::COSTS_SOURCE.parse().expect("near-flow-profile's costs.rs parses")
}

/// The format of a flow's budget breakdown, `near_flow_profile::budget`, as
/// items: one source for near-flow, which records it, and
/// `cargo near-flow budget`, which reads it.
#[doc(hidden)]
#[proc_macro]
pub fn budget_format(_: TokenStream) -> TokenStream {
    near_flow_profile::BUDGET_SOURCE.parse().expect("near-flow-profile's budget.rs parses")
}
