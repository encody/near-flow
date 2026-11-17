//! Procedural macros for `near-flow`. Use them through the `near-flow` crate.

mod analysis;
mod ext;
mod flows;
mod lower;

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

/// Declares a typed interface to another contract.
///
/// `#[near_flow::ext(json)]` (the default) or `#[near_flow::ext(borsh)]` on a
/// trait emits:
///
/// * the usual near-sdk `#[ext_contract]` module (named after the trait in
///   snake case) for code that builds promises by hand, and
/// * a struct with the trait's name whose `at(&account)` constructor returns
///   a client with one method per trait method, each returning a typed
///   [`Call<R>`](https://docs.rs/near-flow) that a flow can `.await`.
#[proc_macro_attribute]
pub fn ext(attr: TokenStream, item: TokenStream) -> TokenStream {
    ext::expand(attr.into(), item.into()).unwrap_or_else(syn::Error::into_compile_error).into()
}
