//! Procedural macros for `near-flow`. Use them through the `near-flow` crate.

mod analysis;
mod ext;
mod flows;
mod gas;
mod hints;
mod lower;
mod source;

use proc_macro::TokenStream;

/// Turns every `async fn` in a `#[near]` impl block into a flow.
///
/// Must sit **above** `#[near]`: it rewrites each `async fn` into ordinary
/// methods (the public entry method plus `#[private]` `__flow_<name>_resume`
/// and `__flow_<name>_finalize`), which `#[near]` then exports as usual.
/// Methods that are not `async` are left untouched.
#[proc_macro_attribute]
pub fn flows(attr: TokenStream, item: TokenStream) -> TokenStream {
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
/// result length cap.
#[proc_macro_attribute]
pub fn ext(attr: TokenStream, item: TokenStream) -> TokenStream {
    ext::expand(attr.into(), item.into()).unwrap_or_else(syn::Error::into_compile_error).into()
}

/// Bumped whenever a message near-flow encodes (continuations, finalizer and
/// wrapper arguments, outcomes) changes layout or bounds; part of every
/// `SCHEMA_HASH`, and checked by near-flow's golden test.
const FORMAT_VERSION: u32 = 1;

#[doc(hidden)]
#[proc_macro]
pub fn format_version(_: TokenStream) -> TokenStream {
    quote::quote!(#FORMAT_VERSION).into()
}
