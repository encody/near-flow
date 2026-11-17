//! `#[near_flow::ext]`: typed interfaces to other contracts.

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::spanned::Spanned;
use syn::{FnArg, ItemTrait, Pat, ReturnType, TraitItem, Type};

enum Format {
    Json,
    Borsh,
}

fn snake_case(s: &str) -> String {
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if c.is_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.extend(c.to_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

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

pub fn expand(attr: TokenStream, item: TokenStream) -> syn::Result<TokenStream> {
    let format = match attr.to_string().trim() {
        "" | "json" => Format::Json,
        "borsh" => Format::Borsh,
        other => {
            return Err(syn::Error::new(
                attr.span(),
                format!("near-flow: expected `json` or `borsh`, found `{other}`"),
            ))
        }
    };
    let input: ItemTrait = syn::parse2(item)?;
    let vis = &input.vis;
    let name = &input.ident;
    let docs: Vec<_> = input.attrs.iter().filter(|a| a.path().is_ident("doc")).collect();
    let module = format_ident!("{}", snake_case(&name.to_string()));
    let sdk_trait = format_ident!("{}Interface", name);
    let format_ty = match format {
        Format::Json => quote!(::near_flow::Json),
        Format::Borsh => quote!(::near_flow::Borsh),
    };

    let mut sdk_items = Vec::new();
    let mut methods = Vec::new();
    for item in &input.items {
        let TraitItem::Fn(m) = item else {
            return Err(syn::Error::new(item.span(), "near-flow: only methods are allowed in an interface"));
        };
        if m.default.is_some() {
            return Err(syn::Error::new(m.span(), "near-flow: interface methods have no body"));
        }
        let method = &m.sig.ident;
        let method_str = method.to_string();
        let m_docs: Vec<_> = m.attrs.iter().filter(|a| a.path().is_ident("doc")).collect();

        let mut arg_names = Vec::new();
        let mut arg_tys = Vec::new();
        let mut has_receiver = false;
        for arg in &m.sig.inputs {
            match arg {
                FnArg::Receiver(_) => has_receiver = true,
                FnArg::Typed(pt) => {
                    let Pat::Ident(pi) = &*pt.pat else {
                        return Err(syn::Error::new(
                            pt.pat.span(),
                            "near-flow: arguments must be identifiers",
                        ));
                    };
                    arg_names.push(pi.ident.clone());
                    arg_tys.push((*pt.ty).clone());
                }
            }
        }
        let ret: Type = match &m.sig.output {
            ReturnType::Default => syn::parse_quote!(()),
            ReturnType::Type(_, t) => unwrap_promise_or_value(t),
        };

        // The near-sdk `#[ext_contract]` copy: same signature, no attributes.
        let mut sdk_sig = m.sig.clone();
        if !has_receiver {
            sdk_sig.inputs.insert(0, syn::parse_quote!(&self));
        }
        let sdk_attrs = match format {
            Format::Json => quote!(),
            Format::Borsh => quote!(#[result_serializer(borsh)]),
        };
        sdk_items.push(quote!(#(#m_docs)* #sdk_attrs #sdk_sig;));

        let keys: Vec<syn::LitStr> =
            arg_names.iter().map(|n| syn::LitStr::new(&n.to_string(), n.span())).collect();
        let args = match format {
            Format::Json => quote! {
                ::near_flow::__private::serde_json::to_vec(&::near_flow::__private::serde_json::json!({
                    #(#keys: #arg_names),*
                }))
                .expect("near-flow: failed to serialize arguments")
            },
            Format::Borsh => quote! {
                ::near_flow::__private::borsh::to_vec(&(#(&#arg_names,)*))
                    .expect("near-flow: failed to serialize arguments")
            },
        };
        methods.push(quote! {
            #(#m_docs)*
            pub fn #method(&self, #(#arg_names: #arg_tys),*) -> ::near_flow::Call<#ret, #format_ty> {
                ::near_flow::Call::new(self.account_id.clone(), #method_str, #args)
            }
        });
    }

    // The near-sdk module is emitted for JSON interfaces only: Borsh
    // arguments in `#[ext_contract]` need per-argument annotations that a
    // plain trait copy does not carry.
    let sdk_module = match format {
        Format::Json => quote! {
            #[doc(hidden)]
            #[::near_flow::__private::near_sdk::ext_contract(#module)]
            #vis trait #sdk_trait {
                #(#sdk_items)*
            }
        },
        Format::Borsh => quote!(),
    };

    Ok(quote! {
        #sdk_module

        #(#docs)*
        #[derive(Clone, Debug, PartialEq, Eq)]
        #vis struct #name {
            account_id: ::near_flow::__private::near_sdk::AccountId,
        }

        impl #name {
            /// The contract deployed at `account_id`.
            pub fn at(account_id: &::near_flow::__private::near_sdk::AccountIdRef) -> Self {
                Self { account_id: account_id.to_owned() }
            }

            pub fn account_id(&self) -> &::near_flow::__private::near_sdk::AccountId {
                &self.account_id
            }

            #(#methods)*
        }
    })
}
