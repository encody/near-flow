//! `#[near_flow::ext(ext_ft)]`: near-sdk's `#[ext_contract(ext_ft)]`, plus a
//! typed builder.
//!
//! ```ignore
//! #[near_flow::ext(ext_ft)]
//! pub trait FungibleToken { fn ft_balance_of(&self, account_id: AccountId) -> U128; }
//!
//! // expands to, roughly:
//! #[doc(hidden)]
//! #[allow(missing_docs)] // near-sdk's module has no docs
//! pub mod __near_flow_ext_ft {
//!     use super::*;
//!     #[near_sdk::ext_contract(__near_sdk_ext_ft)]
//!     pub trait FungibleToken { /* unchanged, minus #[max_result_len], #[reserve_gas] and #[exact_gas] */ }
//! }
//! pub use __near_flow_ext_ft::FungibleToken;
//! pub mod ext_ft {
//!     pub use super::__near_flow_ext_ft::__near_sdk_ext_ft::*; // near-sdk's ext(), ext_on(), builder
//!     pub fn ext_awaitable(account_id: AccountId) -> FungibleTokenAwaitable { .. }
//! }
//! ```
//!
//! Each typed method returns a `Call<R>` with its arguments encoded as
//! near-sdk's generated method encodes them, and builds the promise as it
//! does, starting with the method's `#[reserve_gas(..)]` or `#[exact_gas(..)]`,
//! if it has one, as if the call site had written `.reserve_gas(..)` or
//! `.exact_gas(..)`. `ext_ft::__flow_bounds::<method>()` gives the bounds of the method's
//! argument and result types, for the gas plan.

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::spanned::Spanned;
use syn::{FnArg, Ident, ItemTrait, Pat, ReturnType, TraitItem, Type};

/// `PromiseOrValue<T>` → `T`; anything else unchanged.
fn unwrap_promise_or_value(ty: &Type) -> Type {
    if let Type::Path(p) = ty {
        if let Some(last) = p.path.segments.last() {
            if last.ident == "PromiseOrValue" {
                if let syn::PathArguments::AngleBracketed(a) = &last.arguments {
                    if let Some(syn::GenericArgument::Type(t)) = a.args.first() {
                        return t.clone();
                    }
                }
            }
        }
    }
    ty.clone()
}

/// `#[result_serializer(borsh)]` on a method.
fn is_borsh_result(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| {
        a.path().is_ident("result_serializer") && a.parse_args::<Ident>().is_ok_and(|i| i == "borsh")
    })
}

/// `#[name(..)]` on a method, removed from the attributes, its arguments
/// parsed as `T`.
fn take_attr<T: syn::parse::Parse>(attrs: &mut Vec<syn::Attribute>, name: &str) -> syn::Result<Option<T>> {
    let mut found = None;
    let mut err = None;
    attrs.retain(|a| {
        if a.path().is_ident(name) {
            match a.parse_args::<T>() {
                Ok(v) => found = Some(v),
                Err(e) => err = Some(e),
            }
            false
        } else {
            true
        }
    });
    match err {
        Some(e) => Err(e),
        None => Ok(found),
    }
}

pub fn expand(attr: TokenStream, item: TokenStream) -> syn::Result<TokenStream> {
    let module: Ident = syn::parse2(attr).map_err(|e| {
        syn::Error::new(e.span(), "near-flow: expected the module name, as for `#[ext_contract(ext_ft)]`")
    })?;
    let mut input: ItemTrait = syn::parse2(item)?;
    let vis = input.vis.clone();
    let name = input.ident.clone();
    let sdk_module = format_ident!("__near_sdk_{}", module);
    let wrapper = format_ident!("__near_flow_{}", module);
    let builder = format_ident!("{}Awaitable", name);

    let mut methods = Vec::new();
    let mut bounds = Vec::new();
    for item in &mut input.items {
        let TraitItem::Fn(m) = item else { continue };
        let cap: Option<syn::LitInt> = take_attr(&mut m.attrs, "max_result_len")?;
        let reserve_gas: Option<syn::Expr> = take_attr(&mut m.attrs, "reserve_gas")?;
        let exact_gas: Option<syn::Expr> = take_attr(&mut m.attrs, "exact_gas")?;
        let method = m.sig.ident.clone();
        let method_str = method.to_string();
        let mut docs: Vec<_> = m.attrs.iter().filter(|a| a.path().is_ident("doc")).cloned().collect();
        // The method's gas setting, recorded by profiling as the same
        // setting at the call site is: a floor, for what the callee needs;
        // exact, for a callee the caller chooses (a receiver hook), whose
        // profiled use would be only the tests' callee.
        let setting = match (&reserve_gas, &exact_gas) {
            (Some(_), Some(gas)) => {
                return Err(syn::Error::new(
                    gas.span(),
                    "near-flow: `#[exact_gas]` replaces `#[reserve_gas]`; give one",
                ))
            }
            (Some(gas), None) => Some((quote!(reserve_gas), "Reserves at least", gas)),
            (None, Some(gas)) => Some((quote!(exact_gas), "Reserves exactly", gas)),
            (None, None) => None,
        };
        let setting = setting.map(|(setter, what, gas)| {
            let line = format!(" {what} `{}` (the interface's `{setter}`).", quote!(#gas));
            docs.extend([syn::parse_quote!(#[doc = ""]), syn::parse_quote!(#[doc = #line])]);
            quote!(.#setter(#gas))
        });
        let cfgs: Vec<_> = m.attrs.iter().filter(|a| a.path().is_ident("cfg")).cloned().collect();
        if !m.sig.generics.params.is_empty() {
            return Err(syn::Error::new(
                m.sig.generics.span(),
                "near-flow: generic interface methods are not supported",
            ));
        }

        let mut arg_names = Vec::new();
        let mut arg_tys = Vec::new();
        let mut borsh_args = false;
        for arg in &m.sig.inputs {
            if let FnArg::Typed(pt) = arg {
                borsh_args |= pt.attrs.iter().any(|a| {
                    a.path().is_ident("serializer") && a.parse_args::<Ident>().is_ok_and(|i| i == "borsh")
                });
                let Pat::Ident(pi) = &*pt.pat else {
                    return Err(syn::Error::new(pt.pat.span(), "near-flow: arguments must be identifiers"));
                };
                arg_names.push(pi.ident.clone());
                arg_tys.push((*pt.ty).clone());
            }
        }
        let ret: Type = match &m.sig.output {
            ReturnType::Default => syn::parse_quote!(()),
            ReturnType::Type(_, t) => unwrap_promise_or_value(t),
        };
        let borsh_result = is_borsh_result(&m.attrs);
        let format = if borsh_result { quote!(::near_flow::Borsh) } else { quote!(::near_flow::Json) };
        let result_cap = match &cap {
            Some(lit) => quote!(::core::option::Option::Some(#lit)),
            None => quote!(::core::option::Option::None),
        };
        // Encoded as near-sdk's `#[ext_contract]` encodes them, once.
        let args = if arg_names.is_empty() {
            quote!(::std::vec::Vec::new())
        } else if borsh_args {
            quote!(::near_flow::__private::borsh::to_vec(&(#(&#arg_names,)*)).unwrap_or_else(|_| {
                ::near_flow::__private::near_sdk::env::panic_str("Failed to serialize the cross contract args using Borsh.")
            }))
        } else {
            quote!({
                #[derive(::near_flow::__private::serde::Serialize)]
                #[serde(crate = "::near_flow::__private::serde")]
                struct __FlowArgs<'a> { #(#arg_names: &'a #arg_tys),* }
                ::near_flow::__private::serde_json::to_vec(&__FlowArgs { #(#arg_names: &#arg_names),* })
                    .unwrap_or_else(|_| {
                        ::near_flow::__private::near_sdk::env::panic_str(
                            "Failed to serialize the cross contract args using JSON.",
                        )
                    })
            })
        };
        let args_bound = if arg_names.is_empty() {
            quote!(::core::option::Option::Some(0))
        } else if borsh_args {
            quote!(::near_flow::__private::bound::borsh_fields(&[
                #((&::near_flow::__private::bound::Probe::<#arg_tys>::NEW).borsh_bound()),*
            ]))
        } else {
            json_args_bound(&arg_names, &arg_tys)
        };
        let result_bound = if borsh_result {
            quote!((&::near_flow::__private::bound::Probe::<#ret>::NEW).borsh_bound())
        } else {
            quote!((&::near_flow::__private::bound::Probe::<#ret>::NEW).json_bound())
        };

        let probes = probes();
        bounds.push(quote! {
            #(#cfgs)*
            pub fn #method() -> ::near_flow::__private::bound::CallBounds {
                #probes
                ::near_flow::__private::bound::CallBounds {
                    args: #args_bound,
                    borsh_args: #borsh_args,
                    result: #result_bound,
                    borsh_result: #borsh_result,
                    result_cap: #result_cap,
                }
            }
        });
        methods.push(quote! {
            #(#cfgs)*
            #(#docs)*
            pub fn #method(&self, #(#arg_names: #arg_tys),*) -> ::near_flow::Call<#ret, #format> {
                ::near_flow::Call::__ext(self.account_id.clone(), #method_str, #args, __flow_bounds::#method())#setting
            }
        });
    }

    let doc = format!(
        " Typed builder for [`{name}`]: each method returns a `near_flow::Call<R>`. Start one with `{module}::ext_awaitable(account)`."
    );
    let module_doc = format!(
        " Calls to a contract implementing [`{name}`]: near-sdk's `ext` and near-flow's `ext_awaitable`."
    );
    // The trait goes through `#[ext_contract]` in a hidden module, which the
    // trait's own visibility, and its re-export, keep where it was written:
    // near-sdk's module beside it has no docs, and isn't for users.
    let mut trait_item = input;
    trait_item.vis = syn::parse_quote!(pub);
    let ctor_doc = format!(
        " The typed sibling of near-sdk's `{module}::ext`: methods return `near_flow::Call<R>` instead of `Promise`. \
         Set deposit and gas after the method."
    );
    Ok(quote! {
        #[doc(hidden)]
        #[allow(missing_docs)]
        #vis mod #wrapper {
            #[allow(unused_imports)]
            use super::*;

            #[::near_flow::__private::near_sdk::ext_contract(#sdk_module)]
            #trait_item
        }
        #vis use #wrapper::#name;

        #[doc = #module_doc]
        #vis mod #module {
            #[allow(unused_imports)]
            use super::*;
            pub use super::#wrapper::#sdk_module::*;

            #[doc = #ctor_doc]
            pub fn ext_awaitable(account_id: ::near_flow::__private::near_sdk::AccountId) -> #builder {
                #builder { account_id }
            }

            #[doc = #doc]
            #[derive(Clone, Debug, PartialEq, Eq)]
            pub struct #builder {
                account_id: ::near_flow::__private::near_sdk::AccountId,
            }

            impl #builder {
                /// The account the calls go to.
                pub fn account_id(&self) -> &::near_flow::__private::near_sdk::AccountId {
                    &self.account_id
                }

                #(#methods)*
            }

            /// What each method's signature bounds, for `#[flow]`'s gas plan.
            #[doc(hidden)]
            pub mod __flow_bounds {
                #[allow(unused_imports)]
                use super::*;

                #(#bounds)*
            }
        }
    })
}

/// Brings the bound probes' autoref traits into scope, for
/// `(&Probe::<T>::NEW).json_bound()` and `.borsh_bound()`.
pub fn probes() -> TokenStream {
    quote! {
        #[allow(unused_imports)]
        use ::near_flow::__private::bound::{BorshBound as _, JsonBound as _, NoBorshBound as _, NoJsonBound as _};
    }
}

/// JSON arguments' bound, `Option<usize>` tokens: `{"name":value,..}` with
/// each value at its type's bound (with [`probes`] in scope).
pub fn json_args_bound(names: &[Ident], tys: &[Type]) -> TokenStream {
    // `"name":` before each value.
    let keys = names.iter().map(|n| {
        let name = n.to_string();
        name.strip_prefix("r#").unwrap_or(&name).len() + 3
    });
    quote!(::near_flow::__private::bound::json_object(&[
        #((&::near_flow::__private::bound::Probe::<#tys>::NEW).json_bound().map(|b| b + #keys)),*
    ]))
}
