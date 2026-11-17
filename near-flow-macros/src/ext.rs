//! `#[near_flow::ext(ext_ft)]`: near-sdk's `#[ext_contract(ext_ft)]`, plus a
//! typed builder.
//!
//! ```ignore
//! #[near_flow::ext(ext_ft)]
//! pub trait FungibleToken { fn ft_balance_of(&self, account_id: AccountId) -> U128; }
//!
//! // expands to, roughly:
//! #[near_sdk::ext_contract(__near_sdk_ext_ft)]
//! pub trait FungibleToken { /* unchanged, minus #[max_result_len] */ }
//! pub mod ext_ft {
//!     pub use super::__near_sdk_ext_ft::*;             // near-sdk's ext(), ext_on(), builder
//!     pub fn ext_awaitable(account_id: AccountId) -> FungibleTokenAwaitable { .. }
//! }
//! ```
//!
//! Each typed method returns a `Call<R>` whose builder calls near-sdk's
//! generated method, so argument encoding stays near-sdk's.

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

/// `#[max_result_len(N)]` on a method, removed from the attributes.
fn take_max_result_len(attrs: &mut Vec<syn::Attribute>) -> syn::Result<Option<syn::LitInt>> {
    let mut found = None;
    let mut err = None;
    attrs.retain(|a| {
        if a.path().is_ident("max_result_len") {
            match a.parse_args::<syn::LitInt>() {
                Ok(lit) => found = Some(lit),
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
    let builder = format_ident!("{}Awaitable", name);

    let mut methods = Vec::new();
    for item in &mut input.items {
        let TraitItem::Fn(m) = item else { continue };
        let cap = take_max_result_len(&mut m.attrs)?;
        let method = m.sig.ident.clone();
        let method_str = method.to_string();
        let docs: Vec<_> = m.attrs.iter().filter(|a| a.path().is_ident("doc")).cloned().collect();
        let cfgs: Vec<_> = m.attrs.iter().filter(|a| a.path().is_ident("cfg")).cloned().collect();
        if !m.sig.generics.params.is_empty() {
            return Err(syn::Error::new(
                m.sig.generics.span(),
                "near-flow: generic interface methods are not supported",
            ));
        }

        let mut arg_names = Vec::new();
        let mut arg_tys = Vec::new();
        for arg in &m.sig.inputs {
            if let FnArg::Typed(pt) = arg {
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
        let format =
            if is_borsh_result(&m.attrs) { quote!(::near_flow::Borsh) } else { quote!(::near_flow::Json) };
        let cap = cap.map(|lit| quote!(.max_result_len(#lit)));

        methods.push(quote! {
            #(#cfgs)*
            #(#docs)*
            pub fn #method(&self, #(#arg_names: #arg_tys),*) -> ::near_flow::Call<#ret, #format> {
                let __flow_account_id = self.account_id.clone();
                ::near_flow::Call::__lazy(move |__flow_config: ::near_flow::CallConfig| {
                    super::#sdk_module::ext(__flow_account_id)
                        .with_attached_deposit(__flow_config.deposit)
                        .with_static_gas(__flow_config.static_gas)
                        .with_unused_gas_weight(__flow_config.gas_weight)
                        .#method(#(#arg_names),*)
                })
                .__label(self.account_id.clone(), #method_str)
                #cap
            }
        });
    }

    let doc = format!(
        " Typed builder for [`{name}`]: each method returns a `near_flow::Call<R>`. Start one with `{module}::ext_awaitable(account)`."
    );
    let ctor_doc = format!(
        " The typed sibling of near-sdk's `{module}::ext`: methods return `near_flow::Call<R>` instead of `Promise`. \
         Set deposit and gas after the method."
    );
    Ok(quote! {
        #[::near_flow::__private::near_sdk::ext_contract(#sdk_module)]
        #input

        #vis mod #module {
            #[allow(unused_imports)]
            use super::*;
            pub use super::#sdk_module::*;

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
                pub fn account_id(&self) -> &::near_flow::__private::near_sdk::AccountId {
                    &self.account_id
                }

                #(#methods)*
            }
        }
    })
}
