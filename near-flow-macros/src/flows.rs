//! `#[near_flow::flows]`: code generation for one impl block.

use proc_macro2::TokenStream;
use quote::{format_ident, quote, quote_spanned, ToTokens};
use syn::spanned::Spanned;
use syn::{FnArg, ImplItem, ImplItemFn, ItemImpl, Pat, ReturnType, Type};

use crate::analysis::{check_forbidden, Rewriter};
use crate::lower::{lower, Param};

pub fn expand(attr: TokenStream, item: TokenStream) -> syn::Result<TokenStream> {
    if !attr.is_empty() {
        return Err(syn::Error::new(attr.span(), "near-flow: `#[flows]` takes no arguments"));
    }
    let mut item: ItemImpl = syn::parse2(item)?;
    if item.trait_.is_some() {
        return Err(syn::Error::new(
            item.span(),
            "near-flow: `#[flows]` goes on an inherent `impl` block, above `#[near]`",
        ));
    }
    let has_near = item
        .attrs
        .iter()
        .any(|a| a.path().segments.last().is_some_and(|s| s.ident == "near" || s.ident == "near_bindgen"));
    if !has_near {
        return Err(syn::Error::new(
            item.span(),
            "near-flow: `#[near_flow::flows]` must be placed directly above `#[near]` on the impl block",
        ));
    }

    let mut helpers = TokenStream::new();
    let mut new_items = Vec::new();
    let mut errors = Vec::new();
    for it in std::mem::take(&mut item.items) {
        match it {
            ImplItem::Fn(f) if f.sig.asyncness.is_some() => match expand_flow(f) {
                Ok((public, helper)) => {
                    new_items.extend(public);
                    helpers.extend(helper);
                }
                Err(e) => errors.push(e),
            },
            other => new_items.push(other),
        }
    }
    crate::analysis::combine(errors)?;
    item.items = new_items;

    let (impl_generics, _, where_clause) = item.generics.split_for_impl();
    let self_ty = &item.self_ty;
    Ok(quote! {
        #item

        #[doc(hidden)]
        #[allow(clippy::all, clippy::pedantic, non_snake_case)]
        impl #impl_generics #self_ty #where_clause {
            #helpers
        }
    })
}

struct FlowSig {
    params: Vec<Param>,
    /// Parameters as written for the entry method (minus `mut`).
    entry_params: Vec<TokenStream>,
    ret: Type,
    ok_ty: Type,
    err_ty: Option<Type>,
}

fn analyze_sig(f: &ImplItemFn) -> syn::Result<FlowSig> {
    let sig = &f.sig;
    if !matches!(f.vis, syn::Visibility::Public(_)) {
        return Err(syn::Error::new(sig.ident.span(), "near-flow: a flow must be `pub`"));
    }
    if !sig.generics.params.is_empty() {
        return Err(syn::Error::new(sig.generics.span(), "near-flow: flows cannot be generic"));
    }
    let mut params = Vec::new();
    let mut entry_params = Vec::new();
    let mut inputs = sig.inputs.iter();
    match inputs.next() {
        Some(FnArg::Receiver(r)) if r.reference.is_some() && r.mutability.is_some() => {}
        _ => {
            return Err(syn::Error::new(
                sig.inputs.span(),
                "near-flow: a flow takes `&mut self` (it changes state at every step)",
            ))
        }
    }
    for arg in inputs {
        let FnArg::Typed(pt) = arg else { unreachable!() };
        let Pat::Ident(pi) = &*pt.pat else {
            return Err(syn::Error::new(
                pt.pat.span(),
                "near-flow: flow parameters must be plain identifiers",
            ));
        };
        if pi.by_ref.is_some() || pi.subpat.is_some() {
            return Err(syn::Error::new(
                pt.pat.span(),
                "near-flow: flow parameters must be plain identifiers",
            ));
        }
        if matches!(&*pt.ty, Type::Reference(_)) {
            return Err(syn::Error::new(pt.ty.span(), "near-flow: flow parameters must be owned"));
        }
        params.push(Param {
            ident: pi.ident.clone(),
            mutable: pi.mutability.is_some(),
            ty: (*pt.ty).clone(),
        });
        let attrs = &pt.attrs;
        let ident = &pi.ident;
        let ty = &pt.ty;
        entry_params.push(quote!(#(#attrs)* #ident: #ty));
    }
    let ret: Type = match &sig.output {
        ReturnType::Default => syn::parse_quote!(()),
        ReturnType::Type(_, t) => (**t).clone(),
    };
    let (ok_ty, err_ty) = match result_parts(&ret) {
        Some((ok, err)) => (ok, Some(err)),
        None => (ret.clone(), None),
    };
    Ok(FlowSig { params, entry_params, ret, ok_ty, err_ty })
}

/// `Result<T, E>` (by last path segment) → `(T, E)`.
fn result_parts(ty: &Type) -> Option<(Type, Type)> {
    let Type::Path(p) = ty else { return None };
    let last = p.path.segments.last()?;
    if last.ident != "Result" {
        return None;
    }
    let syn::PathArguments::AngleBracketed(args) = &last.arguments else { return None };
    let mut types = args.args.iter().filter_map(|a| match a {
        syn::GenericArgument::Type(t) => Some(t.clone()),
        _ => None,
    });
    let ok = types.next()?;
    let err = types.next()?;
    Some((ok, err))
}

fn fnv64(s: &str) -> [u8; 8] {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h.to_le_bytes()
}

fn expand_flow(mut f: ImplItemFn) -> syn::Result<(Vec<ImplItem>, TokenStream)> {
    let FlowSig { params, entry_params, ret, ok_ty, err_ty } = analyze_sig(&f)?;
    for a in &f.attrs {
        if a.path().is_ident("flow") {
            return Err(syn::Error::new(
                a.span(),
                "near-flow: `#[flow(..)]` options (`max_iterations`, `stored`, `legacy`) are not \
                 available in v0.1",
            ));
        }
    }
    check_forbidden(&f.block)?;

    let name = f.sig.ident.clone();
    let upper = name.to_string().to_uppercase();
    let meta_const = format_ident!("__FLOW_{}_META", upper);
    let step_fn = format_ident!("__flow_{}_step", name);
    let drive_fn = format_ident!("__flow_{}_drive", name);
    let resume_core = format_ident!("__flow_{}_resume_core", name);
    let abort_core = format_ident!("__flow_{}_abort_core", name);
    let handle_fn = format_ident!("__flow_{}_handle", name);
    let resume_method = format_ident!("__flow_{}_resume", name);
    let finalize_method = format_ident!("__flow_{}_finalize", name);

    let meta_path = quote!(Self::#meta_const);
    let rw = Rewriter { ok_ty: ok_ty.to_token_stream() };
    let lowered = lower(&params, &f.block, &rw, &meta_path)?;

    let name_str = name.to_string();
    let schemas = lowered.layouts.iter().map(|l| {
        let h = fnv64(&format!("near-flow/{name_str}/{l}"));
        quote!([#(#h),*])
    });
    let resume_str = resume_method.to_string();
    let finalize_str = finalize_method.to_string();

    let param_tys: Vec<&Type> = params.iter().map(|p| &p.ty).collect();
    let param_idents: Vec<_> = params.iter().map(|p| &p.ident).collect();
    let witnesses = &lowered.witnesses;
    let join_consts = &lowered.join_consts;
    let arms = lowered.segments.iter().enumerate().map(|(n, s)| {
        let n = n as u16;
        let body = &s.body;
        quote!(#n => { #body })
    });
    let abort_arms = lowered.abort_arms.iter().enumerate().map(|(n, a)| {
        let n = n as u16;
        quote!(#n => { #a })
    });

    let convert = match &err_ty {
        Some(_) => quote! {
            |__flow_r| match __flow_r {
                ::core::result::Result::Ok(v) => ::core::result::Result::Ok(v),
                ::core::result::Result::Err(e) => {
                    #[allow(unused_imports)]
                    use ::near_flow::__private::{ViaDebug as _, ViaDisplay as _};
                    ::core::result::Result::Err((&&::near_flow::__private::ErrorMessage(&e)).flow_message())
                }
            }
        },
        None => quote!(|__flow_r| ::core::result::Result::Ok(__flow_r)),
    };

    let span = f.sig.ident.span();
    // `#[cfg(..)]` on a flow applies to everything generated for it.
    let cfgs: Vec<&syn::Attribute> = f.attrs.iter().filter(|a| a.path().is_ident("cfg")).collect();
    let cfgs = quote!(#(#cfgs)*);
    let helper = quote_spanned! {span=>
        #cfgs
        const #meta_const: ::near_flow::__private::FlowMeta = ::near_flow::__private::FlowMeta {
            name: #name_str,
            resume_method: #resume_str,
            finalize_method: #finalize_str,
            schemas: &[#(#schemas),*],
        };

        #cfgs
        #[allow(unused_variables, unused_mut, unused_braces, unreachable_code, unused_labels, clippy::all)]
        fn #step_fn(
            &mut self,
            mut __flow_params: ::core::option::Option<(#(#param_tys,)*)>,
            __flow_cont: ::near_flow::__private::Continuation,
            __flow_results: ::std::vec::Vec<::near_flow::__private::RawResult>,
            __flow_abort: bool,
        ) -> ::near_flow::__private::Exit<#ret> {
            ::near_flow::__private::begin_step(__flow_abort);
            #(let #witnesses = ::near_flow::__private::Witness::new();)*
            #join_consts
            if !__flow_abort {
                let mut __flow_cont = __flow_cont;
                let mut __flow_results = __flow_results.into_iter();
                '__flow_loop: loop {
                    let ::near_flow::__private::Continuation { step: __flow_step, vars: __flow_vars, .. } =
                        ::core::mem::take(&mut __flow_cont);
                    let mut __flow_vars = __flow_vars.into_iter();
                    match __flow_step {
                        #(#arms)*
                        _ => ::near_flow::__private::near_sdk::env::panic_str("near-flow: unknown step"),
                    }
                }
            }
            let ::near_flow::__private::Continuation { step: __flow_step, vars: __flow_vars, .. } = __flow_cont;
            let mut __flow_vars = __flow_vars.into_iter();
            match __flow_step {
                #(#abort_arms)*
                _ => {}
            }
            ::near_flow::__private::Exit::Aborted
        }

        #cfgs
        fn #drive_fn(
            &mut self,
            __flow_params: ::core::option::Option<(#(#param_tys,)*)>,
            __flow_cont: ::near_flow::__private::Continuation,
            __flow_results: ::std::vec::Vec<::near_flow::__private::RawResult>,
        ) -> ::near_flow::__private::Outcome<#ok_ty> {
            let __flow_outcome =
                self.#step_fn(__flow_params, __flow_cont, __flow_results, false).into_outcome(#convert);
            // Guards that were live at the exit: kept on success,
            // compensated on failure (in this same receipt).
            ::near_flow::__private::settle_guards(self, __flow_outcome.keeps_guards());
            __flow_outcome
        }

        #cfgs
        fn #resume_core(
            &mut self,
            __flow_cont: ::near_flow::__private::Continuation,
            __flow_results: ::std::vec::Vec<::near_flow::__private::RawResult>,
        ) -> ::near_flow::__private::StepOutcome {
            ::near_flow::__private::check_schema(&Self::#meta_const, &__flow_cont);
            self.#drive_fn(::core::option::Option::None, __flow_cont, __flow_results).into_step_outcome()
        }

        #cfgs
        fn #abort_core(&mut self, __flow_cont: ::near_flow::__private::Continuation) {
            if Self::#meta_const.schema_matches(&__flow_cont) {
                let _ = self.#step_fn(::core::option::Option::None, __flow_cont, ::std::vec::Vec::new(), true);
            }
            ::near_flow::__private::settle_guards(self, false);
        }

        #cfgs
        fn #handle_fn() -> ::near_flow::__private::FlowHandle<Self> {
            ::near_flow::__private::FlowHandle {
                meta: &Self::#meta_const,
                resume: Self::#resume_core,
                abort: Self::#abort_core,
            }
        }
    };

    // The public entry method keeps the flow's attributes (docs, `#[payable]`).
    f.attrs.retain(|a| !a.path().is_ident("flow"));
    let attrs = &f.attrs;
    let vis = &f.vis;
    let entry: ImplItem = syn::parse_quote_spanned! {span=>
        #(#attrs)*
        #vis fn #name(&mut self, #(#entry_params),*) -> ::near_flow::__private::near_sdk::PromiseOrValue<#ok_ty> {
            let __flow_outcome = self.#drive_fn(
                ::core::option::Option::Some((#(#param_idents,)*)),
                ::near_flow::__private::Continuation::default(),
                ::std::vec::Vec::new(),
            );
            ::near_flow::__private::entry(Self::#handle_fn(), __flow_outcome)
        }
    };
    let resume_doc = format!(" Resumes flow `{name}` after an awaited call. Generated by near-flow.");
    let resume: ImplItem = syn::parse_quote_spanned! {span=>
        #cfgs
        #[doc = #resume_doc]
        #[private]
        #[result_serializer(borsh)]
        pub fn #resume_method(
            &mut self,
            #[serializer(borsh)] cont: ::near_flow::__private::Continuation,
        ) -> ::near_flow::__private::StepOutcome {
            let results = ::near_flow::__private::read_results();
            self.#resume_core(cont, results)
        }
    };
    let finalize_doc = format!(
        " Finalizes one step of flow `{name}` and schedules what comes next. Generated by near-flow."
    );
    let finalize: ImplItem = syn::parse_quote_spanned! {span=>
        #cfgs
        #[doc = #finalize_doc]
        #[private]
        pub fn #finalize_method(
            &mut self,
            #[serializer(borsh)] cont: ::near_flow::__private::Continuation,
        ) {
            ::near_flow::__private::finalize(self, Self::#handle_fn(), cont)
        }
    };
    Ok((vec![entry, resume, finalize], helper))
}
