//! `#[near_flow::flow]`: code generation for one impl block.

use proc_macro2::TokenStream;
use quote::{ToTokens, format_ident, quote, quote_spanned};
use syn::ext::IdentExt;
use syn::spanned::Spanned;
use syn::{FnArg, Ident, ImplItem, ImplItemFn, ItemImpl, Pat, ReturnType, Type};

use near_flow_gas::costs::defaults;

use crate::analysis::{Rewriter, check_forbidden};
use crate::lower::{Param, ZERO_JOIN_BOUND, ZERO_LOOP_BOUND, lower};

struct Args {
    /// The size caps the budget charges, in bytes.
    caps: crate::gas::SizeCaps,
    /// `unprofiled`: every flow is unprofiled, as with
    /// `#[flow(unprofiled)]`, and there need be no `flow-gas.lock`.
    unprofiled: bool,
    /// A budget above this gives a compile warning: a `Gas` expression,
    /// written as given, and how the warning names it.
    warn_prepaid_gas_above: (TokenStream, String),
    /// A receipt using more than this percentage of its reservation is
    /// reported, in production too.
    report_gas_above_percent: u8,
    /// The most calls an `.await` labels in traces, and notes a continuation
    /// carries. Every build reserves room for them.
    trace_labels: u8,
    trace_notes: u8,
    /// How much, in percent, the contract's state may grow while a flow is in
    /// flight.
    state_headroom: u8,
    /// `max_code_size = <bytes>`: the largest the contract's Wasm will be,
    /// for the contract-wide receipts' defaults when no test recorded its
    /// size (`flow-gas.lock`'s `code_size`, which wins when present).
    max_code_size: Option<u64>,
    /// Every argument but [`UNHASHED_ARGS`], as `key = value` sorted by
    /// key: they are part of the schema hash, but not their order or how a
    /// number is written.
    text: String,
}

const ARGS_EXPECTED: &str = "near-flow: expected `max_result_len = <bytes>`, `max_args_len = <bytes>`, \
                             `max_continuation_len = <bytes>`, `unprofiled`, \
                             `warn_prepaid_gas_above = <Gas>`, `report_gas_above_percent = <percent>`, \
                             `trace_labels = <n>`, `trace_notes = <n>`, `state_headroom = <percent>`, \
                             `max_code_size = <bytes>` or `schema_version = <n>`";

/// The `#[flow(..)]` arguments named in [`ARGS_EXPECTED`], all optional,
/// each at most once.
fn parse_args(attr: TokenStream) -> syn::Result<Args> {
    let mut args = Args {
        caps: crate::gas::SizeCaps {
            result: defaults::MAX_RESULT_LEN,
            args: defaults::MAX_ARGS_LEN,
            continuation: defaults::MAX_CONTINUATION_LEN,
        },
        unprofiled: false,
        warn_prepaid_gas_above: (
            quote!(::near_flow::__private::near_sdk::Gas::from_tgas(500)),
            crate::gas::tgas(500 * crate::gas::TGAS),
        ),
        report_gas_above_percent: 90,
        trace_labels: 8,
        trace_notes: 4,
        state_headroom: 25,
        max_code_size: None,
        text: String::new(),
    };
    let parser = syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated;
    let mut given = std::collections::BTreeMap::new();
    let mut flag = |path: &syn::Path, key: String, value: String| match given.insert(key.clone(), value) {
        None => Ok(()),
        Some(_) => Err(syn::Error::new(path.span(), format!("near-flow: `{key}` is given more than once"))),
    };
    for meta in syn::parse::Parser::parse2(parser, attr)? {
        let nv = match meta {
            syn::Meta::Path(p) if p.is_ident("unprofiled") => {
                args.unprofiled = true;
                flag(&p, "unprofiled".to_owned(), String::new())?;
                continue;
            }
            syn::Meta::NameValue(nv) => nv,
            other => return Err(syn::Error::new(other.span(), ARGS_EXPECTED)),
        };
        let key = nv.path.get_ident().map(ToString::to_string).unwrap_or_default();
        // A number counts by its value: `1`, `01` and `1u32` are one version.
        let value = match &nv.value {
            syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Int(n), .. }) => n.base10_digits().to_owned(),
            other => canonical(other.to_token_stream()),
        };
        if let Some(cap) = match key.as_str() {
            "max_result_len" => Some(&mut args.caps.result),
            "max_args_len" => Some(&mut args.caps.args),
            "max_continuation_len" => Some(&mut args.caps.continuation),
            _ => None,
        } {
            *cap = syn::parse2::<syn::LitInt>(nv.value.to_token_stream())?.base10_parse()?;
        } else if let Some(n) = match key.as_str() {
            "report_gas_above_percent" => Some(&mut args.report_gas_above_percent),
            "trace_labels" => Some(&mut args.trace_labels),
            "trace_notes" => Some(&mut args.trace_notes),
            "state_headroom" => Some(&mut args.state_headroom),
            _ => None,
        } {
            let lit: syn::LitInt = syn::parse2(nv.value.to_token_stream())?;
            *n = lit.base10_parse()?;
            if key == "report_gas_above_percent" && !(1..=100).contains(n) {
                return Err(syn::Error::new(
                    lit.span(),
                    format!("near-flow: `{key}` is a percentage, 1 to 100"),
                ));
            }
        } else if key == "gas" {
            // `gas = "manual"`, and `gas = "unprofiled"` before it was a flag.
            return Err(syn::Error::new(
                nv.span(),
                "near-flow: `gas = ..` is now `unprofiled`: `#[flow(unprofiled)]` (ADR 0007)",
            ));
        } else if key == "warn_prepaid_gas_above" {
            let gas = gas_expr(&key, &nv.value)?;
            args.warn_prepaid_gas_above =
                (gas.to_token_stream(), format!("`{}`", shown(&gas.to_token_stream())));
        } else if key == "max_code_size" {
            let lit: syn::LitInt = syn::parse2(nv.value.to_token_stream())?;
            let size: u64 = lit.base10_parse()?;
            let max = near_flow_gas::costs::fees::MAX_CONTRACT_SIZE;
            if !(1..=max).contains(&size) {
                return Err(syn::Error::new(
                    lit.span(),
                    format!("near-flow: `max_code_size` is in bytes, 1 to the protocol's {max}"),
                ));
            }
            args.max_code_size = Some(size);
        } else if key == "schema_version" {
            // Only checked here: like the other arguments, it reaches
            // the schema hash through `text`.
            let lit: syn::LitInt = syn::parse2(nv.value.to_token_stream())?;
            lit.base10_parse::<u32>()?;
        } else {
            return Err(syn::Error::new(nv.path.span(), ARGS_EXPECTED));
        }
        flag(&nv.path, key, value)?;
    }
    args.text = given
        .iter()
        .filter(|(k, _)| !UNHASHED_ARGS.contains(&k.as_str()))
        .map(|(k, v)| format!("{k} = {v}"))
        .collect::<Vec<_>>()
        .join(", ");
    Ok(args)
}

/// `#[flow(..)]` arguments that change nothing a continuation resumes, so
/// they stay out of the schema hash (ADR 0005): thresholds for diagnostics,
/// and how gas and sizes are planned, which a continuation carries as its
/// reservation and its results' caps (ADR 0007).
const UNHASHED_ARGS: [&str; 8] = [
    "warn_prepaid_gas_above",
    "report_gas_above_percent",
    "unprofiled",
    "max_result_len",
    "max_args_len",
    "max_continuation_len",
    "state_headroom",
    "max_code_size",
];

/// A gas argument's value: an expression of type `Gas` the compiler
/// evaluates, such as `Gas::from_tgas(200)` or a named constant. A bare
/// number would leave its unit unsaid, so it is an error.
fn gas_expr(key: &str, value: &syn::Expr) -> syn::Result<syn::Expr> {
    if let syn::Expr::Lit(lit) = value {
        let example = match &lit.lit {
            syn::Lit::Int(n) => format!("Gas::from_tgas({})", n.base10_digits()),
            _ => "Gas::from_tgas(200)".to_owned(),
        };
        return Err(syn::Error::new(
            value.span(),
            format!("near-flow: `{key}` takes a `Gas` expression, such as `{key} = {example}`"),
        ));
    }
    Ok(value.clone())
}

/// An expression as a message shows it: `Gas::from_tgas(500)`, not
/// `TokenStream`'s `Gas :: from_tgas (500)`.
pub(crate) fn shown(tokens: &TokenStream) -> String {
    let mut text = tokens.to_string();
    for (spaced, tight) in [
        (" :: ", "::"),
        (":: ", "::"),
        (" (", "("),
        ("( ", "("),
        (" )", ")"),
        (" ,", ","),
        (" .", "."),
        (". ", "."),
    ] {
        text = text.replace(spaced, tight);
    }
    text
}

/// A `Gas` expression's value in gas units, for a constant.
fn as_gas(expr: &TokenStream) -> TokenStream {
    quote!(::near_flow::__private::near_sdk::Gas::as_gas(#expr))
}

/// A flow's own `#[flow(..)]` options.
#[derive(Default)]
struct FlowOpts {
    /// `unprofiled`: no `flow-gas.lock` bounds (ADR 0007).
    unprofiled: bool,
    /// `min_prepaid_gas = <Gas>`: the least prepaid gas an unprofiled flow
    /// starts with.
    min_prepaid_gas: Option<syn::Expr>,
}

const FLOW_OPTS_EXPECTED: &str = "near-flow: expected `#[flow(unprofiled)]` or `#[flow(unprofiled, \
                                  min_prepaid_gas = <Gas>)]`";

/// `#[flow(unprofiled, min_prepaid_gas = G)]` on a flow, at most once.
fn parse_flow_opts(attrs: &[syn::Attribute]) -> syn::Result<FlowOpts> {
    let mut opts = FlowOpts::default();
    let mut seen = false;
    for a in attrs.iter().filter(|a| a.path().is_ident("flow")) {
        if std::mem::replace(&mut seen, true) {
            return Err(syn::Error::new(a.span(), "near-flow: a flow takes one `#[flow(..)]`"));
        }
        let mut min_span = None;
        a.parse_nested_meta(|m| {
            if m.path.is_ident("unprofiled") && !opts.unprofiled {
                opts.unprofiled = true;
            } else if m.path.is_ident("min_prepaid_gas") && opts.min_prepaid_gas.is_none() {
                let value: syn::Expr = m.value()?.parse()?;
                opts.min_prepaid_gas = Some(gas_expr("min_prepaid_gas", &value)?);
                min_span = Some(m.path.span());
            } else {
                return Err(m.error(FLOW_OPTS_EXPECTED));
            }
            Ok(())
        })?;
        if let (Some(span), false) = (min_span, opts.unprofiled) {
            return Err(syn::Error::new(
                span,
                "near-flow: `min_prepaid_gas` is for unprofiled flows, `#[flow(unprofiled, min_prepaid_gas = \
                 <Gas>)]`: a profiled flow needs what its lockfile measured",
            ));
        }
    }
    Ok(opts)
}

/// The contract crate's `flow-gas.lock`, and its path, which the build
/// tracks. While profiling, one of an older version is replaced
/// (`cargo near-flow profile` regenerates it).
fn load_lockfile() -> syn::Result<(near_flow_profile::Loaded, String)> {
    use near_flow_profile::{Loaded, Lockfile, profiling};
    let Ok(dir) = std::env::var("CARGO_MANIFEST_DIR") else { return Ok((Loaded::Missing, String::new())) };
    let path = std::path::Path::new(&dir).join(near_flow_profile::FILE_NAME);
    let loaded = Lockfile::load(&path, profiling())
        .map_err(|e| syn::Error::new(proc_macro2::Span::call_site(), format!("near-flow: {e}")))?;
    Ok((loaded, path.display().to_string()))
}

pub fn expand(attr: TokenStream, item: TokenStream) -> syn::Result<TokenStream> {
    let args = parse_args(attr)?;
    // A contract with only unprofiled flows needs no lockfile (ADR 0007 D):
    // one it can't read, stale or of another version, is as good as none.
    use near_flow_profile::Loaded;
    let (loaded, path) = match load_lockfile() {
        Err(_) if args.unprofiled => (Loaded::Missing, String::new()),
        loaded => loaded?,
    };
    let lockfile = match &loaded {
        Loaded::Current(lock) => Some(lock),
        Loaded::Missing | Loaded::Replaced => None,
    };
    // What every step's schema hash shares: near-flow's format and the
    // `#[flow(..)]` arguments, `schema_version` included (ADR 0005).
    let schema_base = format!("near-flow/{}/{}", crate::FORMAT_VERSION, args.text);
    let mut item: ItemImpl = syn::parse2(item)?;
    if item.trait_.is_some() {
        return Err(syn::Error::new(
            item.span(),
            "near-flow: `#[flow]` goes on an inherent `impl` block, above `#[near]`",
        ));
    }
    let has_near = item
        .attrs
        .iter()
        .any(|a| a.path().segments.last().is_some_and(|s| s.ident == "near" || s.ident == "near_bindgen"));
    if !has_near {
        return Err(syn::Error::new(
            item.span(),
            "near-flow: `#[near_flow::flow]` must be placed directly above `#[near]` on the impl block",
        ));
    }

    let self_ty = &*item.self_ty;
    // Without a lockfile, the contract-wide receipts get the defaults.
    let empty = near_flow_profile::Lockfile::new();
    let lock_or_empty = lockfile.unwrap_or(&empty);
    let shared = crate::gas::Shared::from_lock(lock_or_empty, args.max_code_size);
    // Defaults for a contract of the largest size the protocol allows are
    // costly: say so, and how to avoid them.
    let code_size_warning = crate::gas::Shared::assumes_max_code_size(lock_or_empty, args.max_code_size)
        .then(|| {
            let note = format!(
                "near-flow: no code size is known for this contract, so `__flow_note`, `__flow_reject` and \
                 `__flow_wrap` each reserve {} in every flow's budget: enough for a contract of the protocol's \
                 {} bytes. Run `cargo near-flow profile`, which records the size, or declare the largest your \
                 Wasm will be: `#[near_flow::flow(max_code_size = <bytes>)]`",
                crate::gas::tgas(near_flow_gas::costs::defaults::shared(None)),
                near_flow_gas::costs::fees::MAX_CONTRACT_SIZE,
            );
            (note, item.self_ty.span())
        });
    // Named for the block's first flow, so blocks of one contract don't clash.
    let first = item.items.iter().find_map(|it| match it {
        ImplItem::Fn(f) if f.sig.asyncness.is_some() => Some(f.sig.ident.unraw().to_string().to_uppercase()),
        _ => None,
    });
    let contract = Contract {
        lockfile,
        shared,
        schema_base,
        meta: format_ident!("__FLOW_{}_CONTRACT", first.clone().unwrap_or_default()),
        args,
    };
    // A block without flows has none to share it.
    let mut helpers = if first.is_some() { contract_meta(&contract) } else { TokenStream::new() };
    if let (Some(first), Some((note, at))) = (&first, code_size_warning) {
        helpers.extend(compile_warning(
            &format_ident!("__flow_{}_code_size_warning", first.to_lowercase()),
            quote!(true),
            &note,
            at,
        ));
    }
    let mut new_items = Vec::new();
    let mut errors = Vec::new();
    // Whether any flow here needs `flow-gas.lock`.
    let mut profiled = false;
    for it in std::mem::take(&mut item.items) {
        match it {
            ImplItem::Fn(f) if f.sig.asyncness.is_some() => {
                let opts = match parse_flow_opts(&f.attrs) {
                    Ok(o) => o,
                    Err(e) => {
                        errors.push(e);
                        continue;
                    }
                };
                let opts = FlowOpts { unprofiled: opts.unprofiled || contract.args.unprofiled, ..opts };
                profiled |= !opts.unprofiled;
                match expand_flow(f, &contract, &opts, self_ty) {
                    Ok((public, helper)) => {
                        new_items.extend(public);
                        helpers.extend(helper);
                    }
                    Err(e) => errors.push(e),
                }
            }
            other => new_items.push(other),
        }
    }
    crate::analysis::combine(errors)?;
    item.items = new_items;

    let (impl_generics, _, where_clause) = item.generics.split_for_impl();
    let track = match loaded {
        // Rebuilds the contract when the lockfile changes, a replaced one
        // included.
        Loaded::Current(_) | Loaded::Replaced => quote!(
            const _: &[u8] = ::core::include_bytes!(#path);
        ),
        Loaded::Missing if !profiled => TokenStream::new(),
        Loaded::Missing => quote! {
            #[cfg(target_arch = "wasm32")]
            const _: () = ::core::assert!(
                ::near_flow::__private::PROFILE,
                "near-flow: this contract has no flow-gas.lock beside its Cargo.toml. Run `cargo near-flow profile` \
                 with tests that reach every flow, or opt out with `#[flow(unprofiled)]` on a flow or \
                 `#[near_flow::flow(unprofiled)]`."
            );
        },
    };
    Ok(quote! {
        #item

        #track

        #[doc(hidden)]
        #[allow(clippy::all, clippy::pedantic, non_snake_case)]
        impl #impl_generics #self_ty #where_clause {
            #helpers
        }
    })
}

/// The block's `ContractMeta`.
fn contract_meta(contract: &Contract) -> TokenStream {
    let Contract { args, shared, meta, .. } = contract;
    let (report_gas_above_percent, trace_labels, trace_notes, max_args_len) =
        (args.report_gas_above_percent, args.trace_labels, args.trace_notes, args.caps.args);
    let crate::gas::Shared { note: note_gas, reject: reject_gas, wrap: wrap_gas } = *shared;
    let (note_cost, reject_cost, wrap_cost) = (shared.note_cost(), shared.reject_cost(), shared.wrap_cost());
    quote! {
        #[allow(dead_code)]
        const #meta: ::near_flow::__private::ContractMeta = ::near_flow::__private::ContractMeta {
            package: if ::near_flow::__private::PROFILE { ::core::env!("CARGO_PKG_NAME") } else { "" },
            report_gas_above_percent: #report_gas_above_percent,
            trace_labels: #trace_labels,
            trace_notes: #trace_notes,
            max_args_len: #max_args_len,
            note_gas: ::near_flow::__private::Planned::new(#note_gas),
            note_cost: ::near_flow::__private::Planned::new(#note_cost),
            reject_gas: ::near_flow::__private::Planned::new(#reject_gas),
            reject_cost: ::near_flow::__private::Planned::new(#reject_cost),
            wrap_gas: ::near_flow::__private::Planned::new(#wrap_gas),
            wrap_cost: ::near_flow::__private::Planned::new(#wrap_cost),
        };
    }
}

struct FlowSig {
    params: Vec<Param>,
    /// Parameters marked `#[flow(unbounded)]`.
    unbounded: Vec<String>,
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
    let mut unbounded = Vec::new();
    let mut inputs = sig.inputs.iter();
    match inputs.next() {
        Some(FnArg::Receiver(r)) if r.reference.is_some() && r.mutability.is_some() => {}
        _ => {
            return Err(syn::Error::new(
                sig.inputs.span(),
                "near-flow: a flow takes `&mut self` (it changes state at every step)",
            ));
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
        let mut marked = false;
        let mut attrs = Vec::new();
        for a in &pt.attrs {
            if is_unbounded(a)? {
                marked = true;
            } else {
                attrs.push(a);
            }
        }
        if marked {
            unbounded.push(pi.ident.to_string());
        }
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
    Ok(FlowSig { params, unbounded, entry_params, ret, ok_ty, err_ty })
}

/// Whether `a` is `#[flow(unbounded)]`, the only `#[flow(..)]` a parameter
/// or `let` may carry: any other is an error here, not rustc's "cannot find
/// attribute `flow`".
fn is_unbounded(a: &syn::Attribute) -> syn::Result<bool> {
    if !a.path().is_ident("flow") {
        return Ok(false);
    }
    match a.parse_args::<syn::Ident>() {
        Ok(i) if i == "unbounded" => Ok(true),
        _ => Err(syn::Error::new(
            a.span(),
            "near-flow: on a parameter or `let`, `#[flow(..)]` is `#[flow(unbounded)]`; \
             `unprofiled` and `min_prepaid_gas` go on the flow",
        )),
    }
}

/// An unprofiled flow's steps share unused gas rather than reserving it, so
/// `reserve_gas!` and `exact_gas!` written in its body would do nothing
/// (ADR 0007). A helper it shares with a profiled flow may still use them,
/// and so may an item declared in the body.
fn check_no_step_settings(block: &syn::Block) -> syn::Result<()> {
    struct Find(Vec<syn::Error>);
    impl<'ast> syn::visit::Visit<'ast> for Find {
        fn visit_macro(&mut self, m: &'ast syn::Macro) {
            if let Some(name) = m.path.segments.last().map(|s| &s.ident)
                && (name == "reserve_gas" || name == "exact_gas")
            {
                self.0.push(syn::Error::new(
                    name.span(),
                    format!(
                        "near-flow: `{name}!` does nothing in an unprofiled flow, whose steps share unused \
                             gas (ADR 0007): remove it, or profile the flow"
                    ),
                ));
            }
        }
        fn visit_item(&mut self, _: &'ast syn::Item) {}
    }
    let mut find = Find(Vec::new());
    syn::visit::Visit::visit_block(&mut find, block);
    crate::analysis::combine(find.0)
}

/// `#[flow(unbounded)]` applies to a name: one bound more than once in the
/// flow (shadowed, or in another branch) would opt out every binding of it,
/// so it is refused.
fn check_unbounded_names(
    params: &[Param],
    block: &syn::Block,
    unbounded: &std::collections::HashSet<String>,
) -> syn::Result<()> {
    struct Count<'a>(
        &'a std::collections::HashSet<String>,
        std::collections::HashMap<String, Vec<proc_macro2::Span>>,
    );
    impl<'ast> syn::visit::Visit<'ast> for Count<'_> {
        fn visit_pat_ident(&mut self, p: &'ast syn::PatIdent) {
            let name = p.ident.to_string();
            if self.0.contains(&name) {
                self.1.entry(name).or_default().push(p.ident.span());
            }
            syn::visit::visit_pat_ident(self, p);
        }
        // Not the flow's locals: they are never carried.
        fn visit_expr_closure(&mut self, _: &'ast syn::ExprClosure) {}
        fn visit_item(&mut self, _: &'ast syn::Item) {}
    }
    let mut count = Count(unbounded, Default::default());
    for p in params.iter().filter(|p| unbounded.contains(&p.ident.to_string())) {
        count.1.entry(p.ident.to_string()).or_default().push(p.ident.span());
    }
    syn::visit::Visit::visit_block(&mut count, block);
    let mut errors = Vec::new();
    for (name, spans) in count.1.iter().filter(|(_, s)| s.len() > 1) {
        errors.push(syn::Error::new(
            spans[1],
            format!(
                "near-flow: `{name}` is marked `#[flow(unbounded)]` and bound {} times in this flow; the mark \
                 applies to every `{name}`, so give the unbounded one its own name",
                spans.len()
            ),
        ));
    }
    crate::analysis::combine(errors)
}

/// Removes the items (`fn`, `struct`, `impl`, `use`, ..) declared in the
/// body, for the step function to declare before its segments. An item is
/// visible in its whole block, but each segment of a block split at an
/// `.await` is its own code; and an item's `self` is its own, not the
/// contract the segments rename `self` to. Declared together, items of
/// different blocks share one scope, so two of one name are refused.
fn take_items(block: &mut syn::Block) -> syn::Result<Vec<syn::Item>> {
    struct Take(Vec<syn::Item>);
    impl syn::visit_mut::VisitMut for Take {
        fn visit_block_mut(&mut self, b: &mut syn::Block) {
            b.stmts.retain_mut(|s| match s {
                syn::Stmt::Item(item) => {
                    self.0.push(std::mem::replace(item, syn::Item::Verbatim(TokenStream::new())));
                    false
                }
                _ => true,
            });
            syn::visit_mut::visit_block_mut(self, b);
        }
        fn visit_item_mut(&mut self, _: &mut syn::Item) {}
    }
    let mut take = Take(Vec::new());
    syn::visit_mut::VisitMut::visit_block_mut(&mut take, block);
    let mut seen = std::collections::HashSet::new();
    let mut errors = Vec::new();
    for name in take.0.iter().flat_map(item_names) {
        if !seen.insert(name.to_string()) {
            errors.push(syn::Error::new(
                name.span(),
                format!(
                    "near-flow: `{name}` is declared twice in this flow; the items a flow declares share one \
                     scope, so give each its own name"
                ),
            ));
        }
    }
    crate::analysis::combine(errors).map(|()| take.0)
}

/// The names an item declares (none for an `impl` or a glob import).
fn item_names(item: &syn::Item) -> Vec<syn::Ident> {
    fn use_names(tree: &syn::UseTree, out: &mut Vec<syn::Ident>) {
        match tree {
            syn::UseTree::Path(p) => use_names(&p.tree, out),
            syn::UseTree::Name(n) if n.ident != "self" => out.push(n.ident.clone()),
            syn::UseTree::Rename(r) if r.rename != "_" => out.push(r.rename.clone()),
            syn::UseTree::Group(g) => g.items.iter().for_each(|t| use_names(t, out)),
            _ => {}
        }
    }
    let ident = match item {
        syn::Item::Const(i) => &i.ident,
        syn::Item::Enum(i) => &i.ident,
        syn::Item::Fn(i) => &i.sig.ident,
        syn::Item::Mod(i) => &i.ident,
        syn::Item::Static(i) => &i.ident,
        syn::Item::Struct(i) => &i.ident,
        syn::Item::Trait(i) => &i.ident,
        syn::Item::Type(i) => &i.ident,
        syn::Item::Union(i) => &i.ident,
        syn::Item::Macro(syn::ItemMacro { ident: Some(ident), .. }) => ident,
        syn::Item::Use(u) => {
            let mut out = Vec::new();
            use_names(&u.tree, &mut out);
            return out;
        }
        _ => return Vec::new(),
    };
    vec![ident.clone()]
}

/// Removes `#[flow(unbounded)]` from the body's `let`s, returning the names
/// they bind.
fn take_unbounded_lets(block: &mut syn::Block) -> syn::Result<Vec<String>> {
    struct Strip(Vec<String>, Vec<syn::Error>);
    impl syn::visit_mut::VisitMut for Strip {
        // A closure's or nested item's locals are never carried: a mark
        // there would opt out the flow's own local of that name.
        fn visit_expr_closure_mut(&mut self, c: &mut syn::ExprClosure) {
            syn::visit::Visit::visit_expr(&mut Nested(&mut self.1), &c.body);
        }
        fn visit_item_mut(&mut self, i: &mut syn::Item) {
            syn::visit::Visit::visit_item(&mut Nested(&mut self.1), i);
        }
        fn visit_local_mut(&mut self, local: &mut syn::Local) {
            let before = local.attrs.len();
            local.attrs.retain(|a| match is_unbounded(a) {
                Ok(marked) => !marked,
                Err(e) => {
                    self.1.push(e);
                    true
                }
            });
            if local.attrs.len() != before {
                // The names the lowering declares for this `let`.
                let bound = crate::analysis::pattern_bindings(&local.pat);
                self.0.extend(bound.into_iter().map(|b| b.ident.to_string()));
            }
            syn::visit_mut::visit_local_mut(self, local);
        }
    }
    let mut strip = Strip(Vec::new(), Vec::new());
    syn::visit_mut::VisitMut::visit_block_mut(&mut strip, block);
    crate::analysis::combine(strip.1)?;
    Ok(strip.0)
}

/// Refuses `#[flow(..)]` on a `let` in a closure or nested item.
struct Nested<'a>(&'a mut Vec<syn::Error>);

impl<'ast> syn::visit::Visit<'ast> for Nested<'_> {
    fn visit_local(&mut self, local: &'ast syn::Local) {
        for a in local.attrs.iter().filter(|a| a.path().is_ident("flow")) {
            self.0.push(syn::Error::new(
                a.span(),
                "near-flow: `#[flow(unbounded)]` marks the flow's own locals; a closure's or nested \
                 item's are never carried",
            ));
        }
        syn::visit::visit_local(self, local);
    }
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

/// Tokens as hashed: each token's own text, one space between tokens unless
/// a punctuation mark joins the next, and groups by their delimiters. Unlike
/// `TokenStream::to_string`, whose spacing may change between toolchains, it
/// depends only on the tokens.
pub(crate) fn canonical(tokens: TokenStream) -> String {
    use proc_macro2::{Delimiter, Spacing, TokenTree};
    let mut out = String::new();
    for tt in tokens {
        match tt {
            TokenTree::Group(g) => {
                let (open, close) = match g.delimiter() {
                    Delimiter::Parenthesis => ("(", ")"),
                    Delimiter::Brace => ("{", "}"),
                    Delimiter::Bracket => ("[", "]"),
                    Delimiter::None => ("", ""),
                };
                out.push_str(open);
                out.push_str(&canonical(g.stream()));
                out.push_str(close);
                out.push(' ');
            }
            TokenTree::Punct(p) => {
                out.push(p.as_char());
                if p.spacing() == Spacing::Alone {
                    out.push(' ');
                }
            }
            TokenTree::Ident(i) => {
                out.push_str(&i.to_string());
                out.push(' ');
            }
            TokenTree::Literal(l) => {
                out.push_str(&l.to_string());
                out.push(' ');
            }
        }
    }
    out
}

/// `items`, each under the flow's `#[cfg(..)]` attributes: one attribute
/// before several items would gate only the first.
fn gated(cfgs: &TokenStream, items: TokenStream) -> TokenStream {
    match syn::parse2::<syn::File>(items.clone()) {
        Ok(file) => file.items.iter().map(|item| quote!(#cfgs #item)).collect(),
        Err(_) => quote!(#cfgs #items),
    }
}

/// A function that warns, as deprecated code does, when `condition` (a
/// constant the compiler evaluates) holds.
fn compile_warning(
    name: &proc_macro2::Ident,
    condition: TokenStream,
    note: &str,
    at: proc_macro2::Span,
) -> TokenStream {
    quote_spanned! {at=>
        #[allow(dead_code)]
        fn #name() {
            struct Warn<const ON: bool>;
            impl Warn<true> {
                #[deprecated(note = #note)]
                const NOTE: () = ();
            }
            impl Warn<false> {
                const NOTE: () = ();
            }
            let () = Warn::<{ #condition }>::NOTE;
        }
    }
}

pub(crate) fn fnv64(s: &str) -> [u8; 8] {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h.to_le_bytes()
}

/// What the flows of one `#[flow]` block share.
struct Contract<'a> {
    args: Args,
    lockfile: Option<&'a near_flow_profile::Lockfile>,
    shared: crate::gas::Shared,
    schema_base: String,
    /// The `ContractMeta` const.
    meta: Ident,
}

fn expand_flow(
    mut f: ImplItemFn,
    contract: &Contract,
    flow_opts: &FlowOpts,
    self_ty: &Type,
) -> syn::Result<(Vec<ImplItem>, TokenStream)> {
    let Contract { args, lockfile, shared, schema_base, meta: contract } = contract;
    let (lockfile, shared) = (*lockfile, *shared);
    let unprofiled = flow_opts.unprofiled;
    let (max_args_len, result_cap) = (args.caps.args, args.caps.result);
    let FlowSig { params, unbounded, entry_params, ret, ok_ty, err_ty } = analyze_sig(&f)?;
    for a in &f.attrs {
        if a.path().is_ident("result_serializer") {
            return Err(syn::Error::new(
                a.span(),
                "near-flow: a flow's result is always JSON; `#[result_serializer]` is not supported",
            ));
        }
    }
    check_forbidden(&f.block)?;
    if unprofiled {
        check_no_step_settings(&f.block)?;
    }
    // A carried local's type may be inferred in any step, so a continuation
    // is only safe to resume on exactly the flow that created it.
    let flow_code =
        format!("{} {}", canonical(f.sig.to_token_stream()), canonical(f.block.to_token_stream()));

    let name = f.sig.ident.clone();
    let upper = name.unraw().to_string().to_uppercase();
    let meta_const = format_ident!("__FLOW_{}_META", upper);
    let step_fn = format_ident!("__flow_{}_step", name);
    let drive_fn = format_ident!("__flow_{}_drive", name);
    let resume_core = format_ident!("__flow_{}_resume_core", name);
    let handle_fn = format_ident!("__flow_{}_handle", name);
    let outcome_fn = format_ident!("__flow_{}_outcome", name);
    let resume_method = format_ident!("__flow_{}_resume", name);
    let finalize_method = format_ident!("__flow_{}_finalize", name);

    let meta_path = quote!(Self::#meta_const);
    let rw = Rewriter::new(ok_ty.to_token_stream());
    let prefix = format!("__FLOW_{upper}_");
    let mut unbounded: std::collections::HashSet<String> = unbounded.into_iter().collect();
    let mut block = f.block.clone();
    unbounded.extend(take_unbounded_lets(&mut block)?);
    let items = take_items(&mut block)?;
    check_unbounded_names(&params, &block, &unbounded)?;
    let opts = crate::lower::Options {
        meta: &meta_path,
        prefix: &prefix,
        trace_labels: args.trace_labels,
        trace_notes: args.trace_notes,
        max_continuation_len: args.caps.continuation,
        unbounded: &unbounded,
    };
    let lowered = lower(&params, &block, &rw, &opts)?;
    let name_str = name.to_string();
    // Without a lockfile, every site is a gap, as with an empty one. An
    // unprofiled flow has no gaps: it is planned from the defaults.
    let lock = (!unprofiled).then(|| lockfile.and_then(|l| l.flows.get(&name_str)));
    let probes = crate::ext::probes();
    let state_headroom = args.state_headroom;
    let param_names: Vec<Ident> = params.iter().map(|p| p.ident.clone()).collect();
    let param_types: Vec<Type> = params.iter().map(|p| p.ty.clone()).collect();
    let params_bound = crate::ext::json_args_bound(&param_names, &param_types);
    let sizes = crate::gas::FlowSizes {
        state: quote!(::near_flow::__private::bound::state(
            ::near_flow::__private::read_state_len(
                <Self as ::near_flow::__private::near_sdk::state::ContractState>::state_key()
            ),
            #state_headroom,
        )),
        params: quote!({
            #probes
            ::near_flow::__private::bound::params(#params_bound, #max_args_len, __flow_entry_len)
        }),
        outcome: quote!(Self::#outcome_fn()),
    };
    let gas =
        crate::gas::plan(&name_str, &lowered.edges, &lowered.loops, lock, shared, args.caps.clone(), sizes);
    let cap_message = format!(
        "this flow's most expensive path needs more than the {} prepaid gas limit; split it into smaller flows",
        crate::gas::tgas(crate::gas::MAX_PREPAID_GAS)
    );
    if gas.min_budget() > crate::gas::MAX_PREPAID_GAS {
        return Err(syn::Error::new(
            f.sig.ident.span(),
            format!("near-flow: {cap_message} (it needs {})", gas.min_budget_shown().0),
        ));
    }
    let names = crate::gas::Names { prefix: &prefix };
    let budget_const = format_ident!("__FLOW_{}_BUDGET", upper);
    let cost_consts = gas.cost_consts(&names);
    let step_gas = gas.step_gas(&names);
    let budget = gas.budget(&names);
    // An unprofiled flow's declared minimum raises its budget, never lowers
    // it: in the constant the build checks, and in the entry's check.
    let min_prepaid_gas = match &flow_opts.min_prepaid_gas {
        Some(min) => as_gas(&min.to_token_stream()),
        None => quote!(0u64),
    };
    let budget = quote!(::near_flow::__private::gas_max(#budget, #min_prepaid_gas));
    // What guarantees the depths calls reserve (ADR 0010).
    let full_budget = gas.full_budget(&names);
    let full_budget = quote!(::near_flow::__private::gas_max(#full_budget, #min_prepaid_gas));
    let full_const = format_ident!("__FLOW_{}_FULL_BUDGET", upper);
    let has_depth = names.has_depth();
    let costs_fn = format_ident!("__flow_{}_costs", name);
    let costs_fn_item = gas.costs_fn(&names, &costs_fn);
    let sizes = gas.sizes();
    let costs = format_ident!("__flow_costs");
    let runtime_budget = gas.runtime_budget(&names, &costs);
    let full_costs = format_ident!("__flow_full_costs");
    let runtime_full = gas.runtime_budget(&names, &full_costs);
    let breakdown = gas.breakdown();
    let entry_at = names.receipt_at(0);
    // The `.await`s in the entry's receipt (step 0 and the segments it
    // joins into) outside loops: each checks the budget with its calls'
    // arguments as sent, so the check before step 0 leaves them out.
    let entry_awaits: Vec<u16> = {
        let (mut seen, mut stack, mut awaits) = (std::collections::BTreeSet::new(), vec![0usize], Vec::new());
        while let Some(seg) = stack.pop() {
            if seen.insert(seg) {
                let e = &lowered.edges[seg];
                awaits.extend(e.awaits.iter().filter(|a| lowered.outside_loops.contains(a)));
                stack.extend(e.joins.iter().map(|&j| j as usize));
            }
        }
        awaits
    };
    let without_args = gas.without_args(&names, &entry_awaits);
    let max_gas = crate::gas::MAX_PREPAID_GAS;
    let cap_panic = format!("near-flow: flow `{name}`: {cap_message}");
    let depth_panic = format!(
        "near-flow: flow `{name}`: the depths its calls reserve need more than the {} prepaid gas limit: \
         reserve less depth",
        crate::gas::tgas(crate::gas::MAX_PREPAID_GAS)
    );

    let mut gaps = Vec::new();
    if !gas.gaps.is_empty() {
        gaps.push(format!("has no {} bounds for {}", near_flow_profile::FILE_NAME, gas.gaps.join(", ")));
    }
    if !gas.stale.is_empty() {
        let steps: Vec<String> = gas.stale.iter().map(u16::to_string).collect();
        gaps.push(format!("changed since it was profiled at step(s) {}", steps.join(", ")));
    }
    // Defaults would be guesses: a wasm build fails unless it is the profiling
    // build. The entry method evaluates the constant. With no lockfile at
    // all, the contract's one error says so instead of one per flow.
    let gaps_const = format_ident!("__FLOW_{}_GAPS", upper);
    let (gap_error, gap_check) = if gaps.is_empty() || lockfile.is_none() {
        (TokenStream::new(), TokenStream::new())
    } else {
        let advice = if gas.gaps.is_empty() {
            "Run `cargo near-flow profile` to measure it again.".to_owned()
        } else {
            "Add a test that reaches each one and run `cargo near-flow profile`, or mark the flow \
             `#[flow(unprofiled)]`."
                .to_owned()
        };
        let message = format!("near-flow: flow `{name}` {}. {advice}", gaps.join(", and it "));
        (
            quote! {
                #[cfg(target_arch = "wasm32")]
                const #gaps_const: () = ::core::assert!(::near_flow::__private::PROFILE, #message);
            },
            quote! {
                #[cfg(target_arch = "wasm32")]
                let () = Self::#gaps_const;
            },
        )
    };
    // The budget depends on bounds only the compiler knows (constant
    // expressions): a deprecated item the compiler picks only when its
    // condition holds.
    let mut checks = TokenStream::new();
    // The figure the macro knows, and what the compiler adds to it.
    let (known, rest) = gas.min_budget_shown();
    let floor = if flow_opts.min_prepaid_gas.is_some() {
        // A floor, not a term: the budget is the larger.
        ", unless its `min_prepaid_gas` is more"
    } else {
        ""
    };
    let depths = if gas.has_depth() { ", with the depths its calls reserve," } else { "" };
    let budget_note = format!(
        "near-flow: flow `{name}` needs more prepaid gas{depths} than the {} that `warn_prepaid_gas_above` \
         allows, which leaves a calling contract little room: {known}; {rest} make up the rest{floor}",
        args.warn_prepaid_gas_above.1,
    );
    checks.extend(compile_warning(
        &format_ident!("__flow_{}_budget_warning", name),
        {
            let above = as_gas(&args.warn_prepaid_gas_above.0);
            quote!(<#self_ty>::#full_const > #above)
        },
        &budget_note,
        f.sig.ident.span(),
    ));
    // A constant bound of 0 is refused, as a literal one is (in `lower`):
    // the figures above count it as at least 1.
    let loop_bounds = lowered.loops.iter().map(|l| (&l.count, ZERO_LOOP_BOUND));
    let join_bounds = lowered.edges.iter().filter_map(|e| e.join_all.as_ref().map(|c| (c, ZERO_JOIN_BOUND)));
    let zero_checks: Vec<TokenStream> = loop_bounds
        .chain(join_bounds)
        .filter_map(|(count, message)| match count {
            crate::gas::Count::Lit(_) => None,
            crate::gas::Count::Expr(e) => {
                let count = count.tokens();
                // An array length, which the compiler evaluates as it
                // type-checks.
                Some(quote_spanned! {e.span()=>
                    let _: [(); { ::core::assert!(#count >= 1, #message); 0 }] = [];
                })
            }
        })
        .collect();
    if !zero_checks.is_empty() {
        let check_fn = format_ident!("__flow_{}_bound_check", name);
        checks.extend(quote! {
            #[allow(dead_code)]
            fn #check_fn() {
                #(#zero_checks)*
            }
        });
    }
    let gas_warning = if gaps.is_empty() {
        TokenStream::new()
    } else {
        let mut note = format!("near-flow: flow `{name}` {}.", gaps.join("; it "));
        if !(gas.gaps.is_empty() && gas.stale.is_empty()) {
            note.push_str(" Run `cargo near-flow profile`.");
        }
        compile_warning(
            &format_ident!("__flow_{}_gas_warning", name),
            quote!(true),
            &note,
            f.sig.ident.span(),
        )
    };

    let entry_location = crate::analysis::location(f.sig.ident.span());
    let step_locations = lowered.segments.iter().map(|s| s.location.clone().unwrap_or_default());
    let exits = rw.exits.borrow().clone();
    let exit_kinds = exits.iter().map(|(k, _)| k.clone());
    let exit_locations = exits.iter().map(|(_, l)| l.clone());
    let bound_labels = &lowered.bounds;
    let schemas = (0..lowered.segments.len()).map(|n| {
        let h = fnv64(&format!("{schema_base}/{name_str}/{n}/{flow_code}"));
        quote!([#(#h),*])
    });
    let resume_str = resume_method.to_string();
    let finalize_str = finalize_method.to_string();

    let param_tys: Vec<&Type> = params.iter().map(|p| &p.ty).collect();
    let param_idents: Vec<_> = params.iter().map(|p| &p.ident).collect();
    let witnesses = &lowered.witnesses;
    let carried = &lowered.carried;
    let join_consts = &lowered.join_consts;
    let arms = lowered.segments.iter().enumerate().map(|(n, s)| {
        let n = n as u16;
        let body = &s.body;
        quote!(#n => { #body })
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

    let return_check = match &err_ty {
        Some(_) => TokenStream::new(),
        None => {
            let check_fn = format_ident!("__flow_{}_return_check", name);
            quote_spanned! {ret.span()=>
                #[allow(dead_code)]
                fn #check_fn() {
                    #[allow(unused_imports)]
                    use ::near_flow::__private::ProbeInfallible as _;
                    let _: ::near_flow::__private::InfallibleReturn =
                        ::near_flow::__private::ReturnProbe::<#ret>(::core::marker::PhantomData).kind();
                }
            }
        }
    };

    let span = f.sig.ident.span();
    // `#[cfg(..)]` on a flow applies to everything generated for it.
    let cfgs: Vec<&syn::Attribute> = f.attrs.iter().filter(|a| a.path().is_ident("cfg")).collect();
    let cfgs = quote!(#(#cfgs)*);
    let [return_check, gas_warning, checks, gap_error, cost_consts] =
        [return_check, gas_warning, checks, gap_error, cost_consts].map(|items| gated(&cfgs, items));
    let helper = quote_spanned! {span=>
        #cfgs
        const #meta_const: ::near_flow::__private::FlowMeta = ::near_flow::__private::FlowMeta {
            name: #name_str,
            contract: &Self::#contract,
            gas: &[#(#step_gas),*],
            resume_method: #resume_str,
            finalize_method: #finalize_str,
            schemas: &[#(#schemas),*],
            entry: #entry_location,
            steps: &[#(#step_locations),*],
            exits: &[#((#exit_kinds, #exit_locations)),*],
            bounds: &[#(#bound_labels),*],
            unprofiled: #unprofiled,
            outcome: Self::#outcome_fn,
        };

        #return_check

        #gas_warning

        #checks

        #gap_error

        #cost_consts

        #cfgs
        fn #outcome_fn() -> ::near_flow::__private::bound::Size {
            #probes
            ::near_flow::__private::bound::outcome(
                (&::near_flow::__private::bound::Probe::<#ok_ty>::NEW).json_bound(),
                (&::near_flow::__private::bound::Probe::<#ok_ty>::NEW).borsh_bound(),
                #result_cap,
            )
        }

        #cfgs
        #costs_fn_item

        #cfgs
        const #budget_const: u64 = {
            let budget = #budget;
            ::core::assert!(budget <= #max_gas, #cap_panic);
            budget
        };

        #cfgs
        const #full_const: u64 = {
            let full = #full_budget;
            ::core::assert!(full <= #max_gas, #depth_panic);
            full
        };

        #cfgs
        #[allow(unused_variables, unused_mut, unused_braces, unreachable_code, unused_labels, redundant_semicolons, clippy::all)]
        fn #step_fn(
            __flow_this: &mut ::near_flow::__private::State<'_, Self>,
            mut __flow_params: ::core::option::Option<(#(#param_tys,)*)>,
            __flow_cont: ::near_flow::__private::Continuation,
            __flow_results: ::std::vec::Vec<::near_flow::__private::RawResult>,
        ) -> ::near_flow::__private::Exit<#ret> {
            ::near_flow::__private::begin_step(&Self::#meta_const, &__flow_cont);
            #(#items)*
            let _ = (Self::#budget_const, Self::#full_const);
            #(let #witnesses = ::near_flow::__private::Witness::new();)*
            #(let #carried = ::near_flow::__private::bound::CarriedWitness::new();)*
            // Whether this is the entry's receipt, and its parameters'
            // length there: they are charged at it.
            let __flow_entry = __flow_params.is_some();
            let __flow_entry_len = if __flow_entry { ::near_flow::__private::input_len() } else { None };
            // The sizes table and what each receipt costs at it, for the
            // budget checks and each `.await`: a receipt that ends the flow
            // needs neither.
            let __flow_plan = || {
                let __flow_sizes = #sizes;
                let #costs = Self::#costs_fn(&__flow_sizes, ::core::option::Option::None);
                (__flow_sizes, #costs)
            };
            let __flow_budget = |#costs: &[u64]| ::near_flow::__private::gas_max(#runtime_budget, #min_prepaid_gas);
            // The flow's minimum with every size at its bound, and the costs
            // of the full budget given it at `sizes` (ADR 0010).
            let __flow_full = |__flow_sizes: &[::near_flow::__private::bound::Size]| {
                let __flow_minimum = __flow_budget(&__flow_plan().1);
                (__flow_minimum, Self::#costs_fn(__flow_sizes, ::core::option::Option::Some(__flow_minimum)))
            };
            // For a refusal's message: what guarantees the reserved depths.
            let __flow_full_budget = || {
                if !Self::#has_depth {
                    return 0;
                }
                let (_, #full_costs) = __flow_full(&__flow_plan().0);
                ::near_flow::__private::gas_max(#runtime_full, #min_prepaid_gas)
            };
            // An `.await`'s plan. In the entry's receipt it checks the
            // budget, with the arguments of the calls it schedules at what
            // they send (`actual`, outside loops, where later iterations may
            // send more): a shortfall still reverts the whole receipt.
            let __flow_plan_await = |at: ::core::ops::Range<usize>,
                                     actual: bool,
                                     calls: &[::near_flow::__private::Pending]| {
                let (mut __flow_sizes, mut #costs) = __flow_plan();
                if __flow_entry {
                    if actual {
                        ::near_flow::__private::bound::actual_args(&mut __flow_sizes[at], calls);
                        #costs = Self::#costs_fn(&__flow_sizes, ::core::option::Option::None);
                    }
                    let __flow_need = __flow_budget(&#costs);
                    ::near_flow::__private::check_budget(&Self::#meta_const, __flow_need, __flow_need, __flow_full_budget);
                }
                (__flow_sizes, #costs)
            };
            // Before step 0 runs: the arguments of the `.await`s in the
            // entry's receipt at 0, since each of those checks again.
            if __flow_entry {
                let (mut __flow_sizes, __flow_costs) = __flow_plan();
                let __flow_with_args = __flow_budget(&__flow_costs);
                // In native builds, what the budget is made of (`near_flow::budget`).
                #[cfg(not(target_arch = "wasm32"))]
                ::near_flow::__private::budget::record(
                    ::core::env!("CARGO_PKG_NAME"),
                    Self::#meta_const.name,
                    #breakdown,
                    &__flow_sizes,
                    __flow_costs[Self::#entry_at],
                    __flow_with_args,
                );
                #without_args
                let __flow_need = __flow_budget(&Self::#costs_fn(&__flow_sizes, ::core::option::Option::None));
                ::near_flow::__private::check_budget(&Self::#meta_const, __flow_need, __flow_with_args, __flow_full_budget);
            }
            #join_consts
            let mut __flow_cont = __flow_cont;
            let mut __flow_results = __flow_results.into_iter();
            '__flow_loop: loop {
                let ::near_flow::__private::Continuation {
                    step: __flow_step, schema: __flow_schema, vars: __flow_vars, ..
                } = ::core::mem::take(&mut __flow_cont);
                let mut __flow_vars = __flow_vars.into_iter();
                match __flow_step {
                    #(#arms)*
                    _ => ::near_flow::__private::near_sdk::env::panic_str("near-flow: unknown step"),
                }
            }
        }

        #cfgs
        fn #drive_fn(
            __flow_this: &mut ::near_flow::__private::State<'_, Self>,
            __flow_params: ::core::option::Option<(#(#param_tys,)*)>,
            __flow_cont: ::near_flow::__private::Continuation,
            __flow_results: ::std::vec::Vec<::near_flow::__private::RawResult>,
        ) -> ::near_flow::__private::Outcome<#ok_ty> {
            let __flow_guard = ::near_flow::__private::StepGuard;
            let __flow_outcome =
                Self::#step_fn(__flow_this, __flow_params, __flow_cont, __flow_results).into_outcome(#convert);
            // When the flow ends (`Ok`, `Err` or a forward), its in-flight record is dropped.
            ::near_flow::__private::end_step(&__flow_outcome);
            __flow_outcome
        }

        #cfgs
        fn #resume_core(
            __flow_this: &mut ::near_flow::__private::State<'_, Self>,
            __flow_cont: ::near_flow::__private::Continuation,
            __flow_results: ::std::vec::Vec<::near_flow::__private::RawResult>,
        ) -> ::near_flow::__private::StepResult {
            ::near_flow::__private::check_alive(&Self::#meta_const, &__flow_cont);
            Self::#drive_fn(__flow_this, ::core::option::Option::None, __flow_cont, __flow_results).into_step_result()
        }

        #cfgs
        fn #handle_fn() -> ::near_flow::__private::FlowHandle<Self> {
            ::near_flow::__private::FlowHandle {
                meta: &Self::#meta_const,
                resume: Self::#resume_core,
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
            #gap_check
            ::near_flow::__private::check_drain(&Self::#meta_const);
            let __flow_outcome = Self::#drive_fn(
                &mut ::near_flow::__private::State::Borrowed(self),
                ::core::option::Option::Some((#(#param_idents,)*)),
                ::near_flow::__private::Continuation {
                    // Logged before any user code runs (with the `trace` feature).
                    trace: ::near_flow::__private::trace_start(&Self::#meta_const),
                    ..::core::default::Default::default()
                },
                ::std::vec::Vec::new(),
            );
            ::near_flow::__private::entry(Self::#handle_fn(), __flow_outcome)
        }
    };
    // Both internal methods are `#[allow_toolchain_symbol]`: near-sdk reserves
    // exported names starting with `__` for the Rust toolchain, and no
    // toolchain symbol starts with `__flow_`.
    let resume_doc = format!(" Resumes flow `{name}` after an awaited call. Generated by near-flow.");
    let resume: ImplItem = syn::parse_quote_spanned! {span=>
        #cfgs
        #[doc = #resume_doc]
        #[private]
        #[allow_toolchain_symbol]
        pub fn #resume_method(#[serializer(borsh)] cont: ::near_flow::__private::Continuation) {
            let results = ::near_flow::__private::read_results(&cont.caps);
            ::near_flow::__private::trace_resume(&Self::#meta_const, &cont, &results);
            let reporting = ::near_flow::__private::Reporting::of(&cont);
            // The state is read only if a segment that uses `self` runs.
            let mut this = ::near_flow::__private::State::Lazy(::core::option::Option::None);
            let result = Self::#resume_core(&mut this, cont, results);
            this.save();
            ::near_flow::__private::finish_resume(&Self::#meta_const, result, reporting)
        }
    };
    let finalize_doc = format!(
        " Follows one resume step of flow `{name}`: catches a panic and passes the outcome up. Generated by near-flow."
    );
    let finalize: ImplItem = syn::parse_quote_spanned! {span=>
        #cfgs
        #[doc = #finalize_doc]
        #[private]
        #[allow_toolchain_symbol]
        pub fn #finalize_method(#[serializer(borsh)] args: ::near_flow::__private::FinalizeArgs) {
            ::near_flow::__private::finalize(&Self::#meta_const, args)
        }
    };
    Ok((vec![entry, resume, finalize], helper))
}

#[cfg(test)]
mod tests {
    use quote::quote;

    /// Lowers `f`, written after `offset` blank lines.
    fn lowered(f: &str, offset: usize) -> crate::lower::Lowered {
        let f: syn::ImplItemFn = syn::parse_str(&format!("{}{f}", "\n".repeat(offset))).unwrap();
        let sig = super::analyze_sig(&f).unwrap();
        let rw = super::Rewriter::new(quote::ToTokens::to_token_stream(&sig.ok_ty));
        let (meta, unbounded) = (quote!(M), std::collections::HashSet::new());
        let opts = crate::lower::Options {
            meta: &meta,
            prefix: "P_",
            trace_labels: 8,
            trace_notes: 4,
            max_continuation_len: 4096,
            unbounded: &unbounded,
        };
        super::lower(&sig.params, &f.block, &rw, &opts).unwrap()
    }

    /// The lockfile keys a step's code: moving the flow in its file, as an
    /// edit above it does, must not change it, though the trace's locations do.
    #[test]
    fn moving_a_flow_keeps_its_step_layouts() {
        let f = "pub async fn f(&mut self, t: AccountId, xs: Vec<u64>, ys: BoundedVec<u64, 2>) -> u64 {
            let mut n = 0;
            #[max_iterations(3)]
            for x in xs { n += X::at(&t).go(x).await.unwrap_or(0); }
            let all = join_all::<2, _>(ys.map(|y| X::at(&t).go(y))).await;
            n + all.len() as u64
        }";
        let (a, b) = (lowered(f, 0), lowered(f, 7));
        let codes = |l: &crate::lower::Lowered| l.edges.iter().map(|e| e.code.clone()).collect::<Vec<_>>();
        assert_eq!(codes(&a), codes(&b));
        assert_eq!(a.bounds.len(), 1, "a `join_all` can't reach a bound: {:?}", a.bounds);
        assert_ne!(a.bounds, b.bounds, "the trace still says where");
        assert!(a.bounds[0].starts_with("loop at "));
    }

    /// A step that panics before anything else needs no measurement; one
    /// that may first return, or run a macro that might, does.
    #[test]
    fn a_step_that_only_panics_is_found() {
        let step_panics = |after: &str| {
            let f = format!(
                "pub async fn f(&mut self, t: AccountId) -> Result<u64, String> {{
                    let a = X::at(&t).go().await;
                    {after}
                }}"
            );
            lowered(&f, 0).edges[1].panics
        };
        assert!(step_panics("panic!(\"no\")"));
        assert!(step_panics("let b = 1; env::panic_str(\"no\")"));
        assert!(step_panics("unreachable!()"));
        assert!(!step_panics("Ok(1)"));
        assert!(!step_panics("a.map_err(|e| e.to_string())?; panic!()"));
        assert!(!step_panics("if a.is_ok() { return Ok(1); } panic!()"));
        assert!(!step_panics("leave_early!(a); panic!()"), "a macro may expand to `return`");
        assert!(!step_panics("{ panic!() }"), "only the step's own statements count");
        assert!(step_panics("near_sdk::env::abort()"));
        assert!(step_panics("std::process::abort()"));
        assert!(!step_panics("Self::abort(self, 1); Ok(1)"), "a contract's own `abort` returns");
        assert!(!step_panics("orders::abort(&mut o); Ok(1)"));
    }

    /// A loop head that panics in its body can still leave the loop first,
    /// at its bound or condition, so it isn't a receipt that only panics.
    #[test]
    fn a_loop_head_can_leave_before_its_body_panics() {
        let f = "pub async fn f(&mut self, t: AccountId) -> Result<u64, String> {
            let mut a = X::at(&t).go().await;
            #[max_iterations(3)]
            while a.is_err() {
                panic!(\"no\");
                a = X::at(&t).go().await;
            }
            Ok(1)
        }";
        assert!(lowered(f, 0).edges.iter().all(|e| !e.panics));
    }

    /// Gas settings are runtime values that profiling records, so any
    /// expression works, wherever it is written.
    #[test]
    fn gas_settings_can_be_any_expression() {
        for body in [
            quote! { let r = join_all::<3, _>(ks.map(|k| X::at(&t).get(k).reserve_gas(Gas::from_tgas(k.len() as u64)))).await; Ok(a) },
            quote! { let r = X::at(&t).get().reserve_gas(Gas::from_tgas(a)).await; Ok(a) },
            quote! { let g = Gas::from_tgas(5); X::at(&t).go().exact_gas(g).detach(); Ok(a) },
            quote! { if a > 1 { near_flow::reserve_gas!(Gas::from_tgas(self.n)); } Ok(a) },
        ] {
            assert_eq!(expand_err(body.clone()), "", "{body}");
        }
    }

    /// A flow's `#[cfg(..)]` goes on every item generated for it.
    #[test]
    fn every_generated_item_is_gated() {
        let out =
            super::gated(&quote!(#[cfg(feature = "x")]), quote! { fn a() {} fn b() {} const C: u64 = 1; });
        assert_eq!(out.to_string().matches("cfg").count(), 3, "{out}");
    }

    #[test]
    fn an_unbounded_name_bound_twice_is_refused() {
        let err = expand_err(quote! {
            #[flow(unbounded)] let s = String::new();
            let _ = X::at(&t).go().await;
            if a > 1 { let s = 1u8; }
            Ok(a)
        });
        assert!(err.contains("`s` is marked `#[flow(unbounded)]` and bound 2 times"), "{err}");
        let fine = expand_err(
            quote! { #[flow(unbounded)] let s = String::new(); let _ = X::at(&t).go().await; Ok(a) },
        );
        assert!(!fine.contains("bound"), "{fine}");
        let closure = expand_err(quote! {
            #[flow(unbounded)] let s = String::new();
            let _ = X::at(&t).go().await;
            let n = [1u8].iter().map(|s| *s).count();
            Ok(a + n as u64)
        });
        assert!(!closure.contains("bound"), "a closure's `s` isn't the flow's: {closure}");
        let marked_in_closure = expand_err(quote! {
            let s = String::new();
            let _ = X::at(&t).go().await;
            let f = || { #[flow(unbounded)] let s = 1u8; s };
            Ok(a + s.len() as u64 + f() as u64)
        });
        assert!(marked_in_closure.contains("marks the flow's own locals"), "{marked_in_closure}");
    }

    #[test]
    fn a_local_takes_only_flow_unbounded() {
        for attr in [quote!(#[flow(unbouned)]), quote!(#[flow(unprofiled)]), quote!(#[flow(unbounded, x)])] {
            let err = expand_err(quote! { #attr let s = String::new(); let _ = X::at(&t).go().await; Ok(a) });
            assert!(err.contains("`#[flow(..)]` is `#[flow(unbounded)]`"), "{attr}: {err}");
        }
    }

    #[test]
    fn gas_arguments_parse_and_are_checked() {
        let args = super::parse_args(quote!(
            warn_prepaid_gas_above = Gas::from_tgas(200),
            report_gas_above_percent = 75
        ))
        .unwrap();
        assert_eq!(args.warn_prepaid_gas_above.1, "`Gas::from_tgas(200)`");
        let shown = |t| super::shown(&t);
        assert_eq!(shown(quote!(near_sdk::Gas::from_tgas(LIMIT + 1))), "near_sdk::Gas::from_tgas(LIMIT + 1)");
        assert_eq!(
            shown(quote!(Gas::from_ggas(200_500).saturating_mul(2))),
            "Gas::from_ggas(200_500).saturating_mul(2)"
        );
        assert_eq!(args.report_gas_above_percent, 75);
        let err = super::parse_args(quote!(warn_prepaid_gas_above = 200)).err().unwrap().to_string();
        assert!(
            err.contains("takes a `Gas` expression, such as `warn_prepaid_gas_above = Gas::from_tgas(200)`"),
            "{err}"
        );
        let err = super::parse_args(quote!(report_gas_above_percent = 0)).err().unwrap().to_string();
        assert!(err.contains("a percentage, 1 to 100"), "{err}");
        assert!(super::parse_args(quote!(report_gas_above_percent = 101)).is_err());
        assert!(super::parse_args(quote!(warn_prepaid_gas_above = "x")).is_err());
        assert!(super::parse_args(quote!(warn_prepaid_gas_above = LIMIT)).is_ok(), "a named constant");
        // Diagnostics don't reach the schema hash; other arguments do.
        let text = |a| super::parse_args(a).unwrap().text;
        assert_eq!(
            text(quote!(report_gas_above_percent = 75, warn_prepaid_gas_above = Gas::from_tgas(200))),
            text(quote!())
        );
        assert_ne!(text(quote!(schema_version = 2, report_gas_above_percent = 75)), text(quote!()));
    }

    /// Without a lockfile (this crate has none), every site is a gap: native
    /// builds warn, and a wasm build that isn't profiling fails with one
    /// error for the contract, not one more per flow, saying how to fix it.
    #[test]
    fn a_missing_lockfile_makes_every_site_a_gap() {
        let item = quote! {
            #[near]
            impl C {
                pub async fn f(&mut self, t: AccountId) -> u64 {
                    let _ = X::at(&t).go().await;
                    1
                }
            }
        };
        let out = super::expand(proc_macro2::TokenStream::new(), item).unwrap().to_string();
        assert!(out.contains("the entry (never profiled)"), "{out}");
        assert!(out.contains("cfg (target_arch = \"wasm32\")") && out.contains("PROFILE"), "{out}");
        assert!(out.contains("warn_prepaid_gas_above"), "the budget warning is emitted: {out}");
        assert!(out.contains("no flow-gas.lock beside its Cargo.toml"), "{out}");
        assert!(out.contains("tests that reach every flow") && out.contains("#[flow(unprofiled)]"), "{out}");
        assert!(!out.contains("__FLOW_F_GAPS"), "no error of the flow's own: {out}");
    }

    /// An `.await` writes and checks the layout of the locals it carries
    /// with a bound, beside any it carries unbounded.
    #[test]
    fn carried_layouts_reach_the_schema() {
        let out = |body: proc_macro2::TokenStream| {
            let item = quote! {
                #[near]
                impl C {
                    pub async fn f(&mut self, t: AccountId) -> u64 {
                        #body
                    }
                }
            };
            super::expand(quote!(unprofiled), item).unwrap().to_string()
        };
        let bounded = out(quote! { let n = 1u64; let _ = X::at(&t).go().await; n });
        assert!(bounded.contains("await_exit (1u16 , __flow_cw0 . layout ()"), "{bounded}");
        assert!(
            bounded.contains("check_layout (& Self :: __FLOW_F_META , 1u16 , __flow_cw0 . layout ()"),
            "{bounded}"
        );
        let mixed = out(quote! {
            #[flow(unbounded)] let s = String::new(); let n = 1u64; let _ = X::at(&t).go().await; s.len() as u64 + n
        });
        assert!(mixed.contains("__flow_cw0 . bind (& (& n , ())"), "only the bounded local: {mixed}");
        assert!(mixed.contains("await_exit (1u16 , __flow_cw0 . layout ()"), "{mixed}");
    }

    #[test]
    fn hashed_tokens_ignore_spacing_but_not_tokens() {
        let canonical = |s: &str| super::canonical(s.parse().unwrap());
        assert_eq!(canonical("a  ::  b( c ,d ) { x }"), canonical("a::b(c,d){x}"));
        assert_ne!(canonical("a::b"), canonical("a: :b"), "`::` is one token, `: :` two");
        assert_ne!(canonical("a b"), canonical("ab"));
    }

    /// A contract with one flow, whose body is `body`.
    fn contract(body: proc_macro2::TokenStream) -> proc_macro2::TokenStream {
        quote! {
            #[near]
            impl C {
                pub async fn f(&mut self, a: u64) -> Result<u64, String> { #body }
            }
        }
    }

    fn expand_err(body: proc_macro2::TokenStream) -> String {
        match super::expand(proc_macro2::TokenStream::new(), contract(body)) {
            Ok(_) => String::new(),
            Err(e) => e.to_string(),
        }
    }

    /// The expansion of a contract with one flow, under `attr`.
    fn expand_ok(attr: proc_macro2::TokenStream) -> String {
        expand_body(attr, quote!(Ok(a)))
    }

    /// The expansion of a contract whose flow has `body`, under `attr`.
    fn expand_body(attr: proc_macro2::TokenStream, body: proc_macro2::TokenStream) -> String {
        super::expand(attr, contract(body)).unwrap().to_string()
    }

    /// The `warn_prepaid_gas_above` warning gives the figure the macro
    /// knows, and says what it leaves out.
    #[test]
    fn the_budget_warning_gives_a_figure() {
        let attr = quote!(unprofiled, max_code_size = 300_000, warn_prepaid_gas_above = Gas::from_tgas(1));
        let plain = expand_body(attr.clone(), quote! { let _ = X::at(&t).go().await; Ok(a) });
        assert!(plain.contains("little room: at least "), "{plain}");
        assert!(plain.contains(" Tgas before sizes; sizes make up the rest\""), "{plain}");
        // A constant join bound multiplies the fee for creating each call.
        let joined = expand_body(attr.clone(), quote! { let _ = join_all::<MAX, _>(calls).await; Ok(a) });
        assert!(joined.contains("as constants as 1; sizes or those bounds make up the rest\""), "{joined}");
        let looped = expand_body(
            attr.clone(),
            quote! {
                #[max_iterations(MAX)]
                for i in items { let _ = X::at(&t).go().await; }
                Ok(a)
            },
        );
        assert!(
            looped.contains(
                "counting bounds written as constants as 1; sizes or those bounds make up the rest"
            ),
            "{looped}"
        );
        // A constant bound on a way on that loses to another when it is small.
        let hidden = expand_body(
            attr.clone(),
            quote! {
                if c {
                    let _ = X::at(&t).go().await;
                    let _ = X::at(&t).go().await;
                    let _ = X::at(&t).go().await;
                } else {
                    let _ = join_all::<MAX, _>(calls).await;
                }
                Ok(a)
            },
        );
        assert!(hidden.contains("sizes or those bounds make up the rest"), "{hidden}");
        // `min_prepaid_gas` is a floor: it replaces the budget, not adds to it.
        let floor = super::expand(
            attr,
            quote! {
                #[near]
                impl C {
                    #[flow(unprofiled, min_prepaid_gas = Gas::from_tgas(400))]
                    pub async fn f(&mut self, a: u64) -> Result<u64, String> { Ok(a) }
                }
            },
        )
        .unwrap()
        .to_string();
        assert!(floor.contains("sizes make up the rest, unless its `min_prepaid_gas` is more\""), "{floor}");
    }

    /// Without a recorded or declared code size, the contract-wide
    /// receipts' defaults are for a 4 MiB contract, and the build says so.
    #[test]
    fn the_largest_code_size_is_assumed_out_loud() {
        assert!(expand_ok(quote!(unprofiled)).contains("no code size is known for this contract"));
        let declared = expand_ok(quote!(unprofiled, max_code_size = 300_000));
        assert!(!declared.contains("no code size is known"), "{declared}");
        let none = super::parse_args(quote!(max_code_size = 0)).err().unwrap().to_string();
        assert!(none.contains("1 to the protocol's 4194304"), "{none}");
        let over = super::parse_args(quote!(max_code_size = 4194305)).err().unwrap().to_string();
        assert!(over.contains("1 to the protocol's 4194304"), "{over}");
    }

    /// A `.forward()` anywhere but the flow's tail is a compile error.
    #[test]
    fn a_forward_must_be_returned() {
        let expanded = |body: proc_macro2::TokenStream| {
            let item = quote! {
                #[near]
                impl C {
                    #[flow(unprofiled)]
                    pub async fn f(&mut self, t: AccountId) -> u64 { #body }
                }
            };
            super::expand(proc_macro2::TokenStream::new(), item).unwrap().to_string()
        };
        let stray = "must be returned";
        for body in [
            quote! { let f = X::at(&t).get().forward(); 1 },
            quote! { if self.n > 1 { let _ = X::at(&t).get().forward(); } 1 },
            quote! { let v = X::at(&t).get().await; let _ = || X::at(&t).get().forward(); 1 },
            quote! { let v = X::at(&t).get().await; drop(X::at(&t).get().forward()); 1 },
        ] {
            assert!(expanded(body.clone()).contains(stray), "{body}");
        }
        for body in [
            quote! { X::at(&t).get().forward() },
            quote! { if self.n > 1 { return X::at(&t).get().forward(); } 1 },
            quote! { let v = X::at(&t).get().await; return X::at(&t).get().forward(); },
        ] {
            assert!(!expanded(body.clone()).contains(stray), "{body}");
        }
    }

    /// The items a flow declares share one scope.
    #[test]
    fn items_of_one_name_in_two_blocks_are_refused() {
        let err = expand_err(quote! {
            if a > 1 { const LIMIT: u64 = 1; } else { const LIMIT: u64 = 2; }
            { use std::fmt::Write; } { use std::io::Write; }
            Ok(a)
        });
        assert!(err.contains("`LIMIT` is declared twice"), "{err}");
        assert!(
            expand_err(quote! { { use std::fmt::Write as _; } { use std::io::Write as _; } Ok(a) })
                .is_empty()
        );
    }

    /// A step gas setting written in an unprofiled flow would do nothing.
    #[test]
    fn step_gas_settings_need_a_profiled_flow() {
        for setting in [quote!(reserve_gas), quote!(exact_gas)] {
            let item = quote! {
                #[near]
                impl C {
                    #[flow(unprofiled)]
                    pub async fn f(&mut self) -> u64 { if self.n > 1 { near_flow::#setting!(Gas::from_tgas(1)); } 1 }
                }
            };
            let err = super::expand(proc_macro2::TokenStream::new(), item).unwrap_err().to_string();
            assert!(err.contains("does nothing in an unprofiled flow"), "{err}");
        }
    }

    #[test]
    fn accepts_supported_positions() {
        for body in [
            quote! { let Ok(()) = X::at(&t).go().await else { return Err("x".into()); }; Ok(a) },
            quote! { match X::at(&t).get().await { Ok(Ok(v)) => Ok(v), _ => Err("x".into()) } },
            quote! { let v = X::at(&t).get().await.map_err(|_| "r".to_string())?.unwrap_or(0); Ok(v) },
            quote! { let v = add(a, X::at(&t).get().await); Ok(v) },
            quote! { let v = if a > 1 { X::at(&t).get().await.ok() } else { None }; Ok(a) },
        ] {
            assert_eq!(expand_err(body.clone()), "", "{body}");
        }
    }

    #[test]
    fn rejects_work_before_the_await_in_its_statement() {
        let err = expand_err(quote! { let v = foo(a(), X::at(&t).get().await); Ok(v) });
        assert!(err.contains("only the call builder may be evaluated before an `.await`"), "{err}");
        let err = expand_err(quote! { let v = self.x + X::at(&t).get().await; Ok(v) });
        assert!(err.contains("only the call builder"), "{err}"); // The call is built before `n` is read, so it must not change `n`.
        let err = expand_err(quote! { let v = add(n, X::at(&t).get(bump(&mut n)).await); Ok(v) });
        assert!(err.contains("`n` is read before this `.await`"), "{err}");
        let err = expand_err(quote! { let v = [n, X::at(&t).get(m!(n)).await]; Ok(v) });
        assert!(err.contains("`n` is read before"), "{err}");
    }

    #[test]
    fn rejects_unsupported_positions() {
        let err = expand_err(quote! { loop { X::at(&t).go().await; } });
        assert!(err.contains("a loop containing `.await` needs a bound"), "{err}");
        let err = expand_err(quote! { let f = || X::at(&t).go().await; Ok(a) });
        assert!(err.contains("inside a closure"), "{err}");
        let err = expand_err(quote! { if a > 1 && X::at(&t).ok().await { } Ok(a) });
        assert!(err.contains("right of `&&`"), "{err}");
        let err = expand_err(
            quote! { let Some(x) = o else { X::at(&t).go().await; return Err("e".into()); }; Ok(a) },
        );
        assert!(err.contains("not in a supported position"), "{err}");
    }

    #[test]
    fn loop_bounds_are_required_and_checked() {
        let err = expand_err(quote! { for x in v { X::at(&t).go().await; } Ok(a) });
        assert!(err.contains("a loop containing `.await` needs a bound"), "{err}");
        let err =
            expand_err(quote! { #[max_iterations(3, on_overrun = fail)] loop { X::at(&t).go().await; } });
        assert!(err.contains("`max_iterations` takes one bound"), "{err}");
        let err = expand_err(quote! { #[max_iterations(0)] loop { X::at(&t).go().await; } Ok(a) });
        assert!(err.contains("never runs"), "{err}");
        let err = expand_err(quote! {
            let x = #[max_iterations(3)] loop { X::at(&t).go().await; };
            Ok(x)
        });
        assert!(err.contains("has no value"), "{err}");
        let err = expand_err(quote! {
            #[max_iterations(3)] loop { X::at(&t).go().await; break 1; }
            Ok(a)
        });
        assert!(err.contains("has no value"), "{err}");
        let err = expand_err(quote! { #[max_iterations(3)] for x in v { f(x); } Ok(a) });
        assert!(err.contains("only applies to loops containing `.await`"), "{err}");
        let err = expand_err(quote! { while X::at(&t).ok().await { } Ok(a) });
        assert!(err.contains("`.await` in a loop condition"), "{err}");
        let ok = quote! {
            #[max_iterations(3)]
            'outer: while a > 0 {
                X::at(&t).go().await;
                loop { break 'outer; }
            }
            Ok(a)
        };
        assert_eq!(expand_err(ok), "");
    }

    #[test]
    fn join_all_bounds_are_written_and_from_1_to_128() {
        let err = expand_err(quote! { let r = join_all(calls).await; Ok(a) });
        assert!(err.contains("write `join_all`'s bound"), "{err}");
        let err = expand_err(quote! { let r = join_all::<0, _>(calls).await; Ok(a) });
        assert!(err.contains("joins no calls"), "{err}");
        let err = expand_err(quote! { let r = join_all::<200, _>(calls).await; Ok(a) });
        assert!(err.contains("at most 128 receipts"), "{err}");
        assert_eq!(expand_err(quote! { let r = join_all::<MAX, _>(calls).await; Ok(a) }), "");
        let err = expand_err(quote! { let j = join_all::<3, _>(calls); let r = j.await; Ok(a) });
        assert!(err.contains("await a `join!` or `join_all` where it's built"), "{err}");
        let shadowed = quote! {
            let j = join_all::<3, _>(calls);
            let j = X::at(&t).go();
            let r = j.await;
            Ok(a)
        };
        assert_eq!(expand_err(shadowed), "", "a later `let j` shadows the join");
    }

    #[test]
    fn rejects_flows_over_the_gas_cap() {
        let awaits = (0..45).map(|_| quote! { let _ = X::at(&t).go().await; });
        let err = expand_err(quote! { #(#awaits)* Ok(a) });
        assert!(
            err.contains("more than the 1000.0 Tgas prepaid gas limit")
                && err.contains("it needs at least 1001.2 Tgas before sizes"),
            "{err}"
        );
        let awaits = (0..44).map(|_| quote! { let _ = X::at(&t).go().await; });
        assert_eq!(expand_err(quote! { #(#awaits)* Ok(a) }), "");
    }

    #[test]
    fn any_edit_to_a_flow_changes_every_step_hash() {
        let schemas = |first: proc_macro2::TokenStream| {
            let item = quote! {
                #[near]
                impl C {
                    pub async fn f(&mut self, t: AccountId) -> u64 {
                        #first
                        let _ = X::at(&t).go().await;
                        amount
                    }
                }
            };
            let out = super::expand(proc_macro2::TokenStream::new(), item).unwrap().to_string();
            let (start, end) = (out.find("schemas :").unwrap(), out.find("entry :").unwrap());
            out[start..end].to_owned()
        };
        // Only step 0 changes, but step 1 restores `amount`, whose type step 0 infers.
        let a = schemas(quote! { let amount = 5u64; });
        let b = schemas(quote! { let amount = 5u128; });
        assert_ne!(a, b);
    }

    /// Every step's schema hash, for a flow with `body` in an impl block
    /// with `attr`.
    fn schemas(attr: proc_macro2::TokenStream, body: proc_macro2::TokenStream) -> String {
        let item = quote! {
            #[near]
            impl C {
                pub async fn f(&mut self, t: AccountId) -> u64 {
                    #body
                }
            }
        };
        let out = super::expand(attr, item).unwrap().to_string();
        let (start, end) = (out.find("schemas :").unwrap(), out.find("entry :").unwrap());
        out[start..end].to_owned()
    }

    #[test]
    fn flows_arguments_are_in_every_step_hash() {
        let schemas = |attr| schemas(attr, quote! { let _ = X::at(&t).go().await; 1 });
        let plain = schemas(quote!(unprofiled));
        assert_ne!(plain, schemas(quote!(unprofiled, trace_notes = 2)));
        assert_eq!(plain, schemas(quote!(unprofiled, max_result_len = 64)), "sizes are planning");
        let v1 = schemas(quote!(unprofiled, schema_version = 1));
        assert_ne!(plain, v1, "adding a schema version rejects continuations written before");
        assert_ne!(v1, schemas(quote!(unprofiled, schema_version = 2)), "so does bumping it");
        assert_eq!(v1, schemas(quote!(unprofiled, schema_version = 1)));
        // How the arguments are written doesn't count.
        assert_eq!(v1, schemas(quote!(schema_version = 1, unprofiled)), "order");
        assert_eq!(v1, schemas(quote!(unprofiled, schema_version = 1,)), "a trailing comma");
        assert_eq!(v1, schemas(quote!(unprofiled, schema_version = 01)), "leading zeros");
        assert_eq!(v1, schemas(quote!(unprofiled, schema_version = 1u32)), "a suffix");
    }

    /// Reformatting a flow doesn't change its hashes: they cover its tokens.
    #[test]
    fn formatting_does_not_change_a_flow_hash() {
        let written = schemas(
            quote!(unprofiled),
            "let x = -1i64; let y = !true && x == -1;\n\n  let _ = X::at(&t).go().await; if y { 1 } else { 2 }"
                .parse()
                .unwrap(),
        );
        let packed = schemas(
            quote!(unprofiled),
            "let x=-1i64;let y=!true&&x==-1;let _=X::at(&t).go().await;if y{1}else{2}".parse().unwrap(),
        );
        assert_eq!(written, packed);
        let changed = schemas(
            quote!(unprofiled),
            "let x=-1i64;let y=!true&&x==-2;let _=X::at(&t).go().await;if y{1}else{2}".parse().unwrap(),
        );
        assert_ne!(written, changed, "a changed token does");
    }

    #[test]
    fn rejects_bad_and_repeated_arguments() {
        let item = quote! {
            #[near]
            impl C {}
        };
        let err = |attr| super::expand(attr, item.clone()).err().map(|e| e.to_string()).unwrap_or_default();
        assert!(!err(quote!(schema_version = "2")).is_empty(), "a string");
        assert!(!err(quote!(schema_version = -1)).is_empty(), "a negative number");
        assert!(!err(quote!(schema_version = 4294967296)).is_empty(), "over u32");
        assert!(
            err(quote!(version = 1)).contains("`schema_version = <n>`"),
            "an unknown name lists the known ones"
        );
        for repeated in [quote!(schema_version = 1, schema_version = 2), quote!(unprofiled, unprofiled)] {
            assert!(err(repeated.clone()).contains("is given more than once"), "{repeated}");
        }
    }

    /// `#[flow(..)]` takes `unprofiled` and, with it, `min_prepaid_gas`.
    #[test]
    fn flow_options_parse_and_are_checked() {
        let flow = |opts: proc_macro2::TokenStream| {
            quote! {
                #[near]
                impl C {
                    #opts
                    pub async fn f(&mut self) -> u64 { 1 }
                }
            }
        };
        let expand = |attr, opts| super::expand(attr, flow(opts)).map(|t| t.to_string());
        let err = |attr, opts| expand(attr, opts).err().map(|e| e.to_string()).unwrap_or_default();
        let none = proc_macro2::TokenStream::new;
        let out = expand(none(), quote!(#[flow(unprofiled, min_prepaid_gas = Gas::from_tgas(120))])).unwrap();
        assert!(out.contains("unprofiled : true") && out.contains("gas_max"), "{out}");
        assert!(!out.contains("never profiled"), "an unprofiled flow has no gaps: {out}");
        assert!(!out.contains("no flow-gas.lock beside"), "nor needs a lockfile: {out}");
        assert!(!out.contains("# [flow"), "the attribute isn't passed on to `#[near]`: {out}");
        assert!(
            err(none(), quote!(#[flow(min_prepaid_gas = Gas::from_tgas(120))]))
                .contains("for unprofiled flows")
        );
        assert!(
            err(none(), quote!(#[flow(unprofiled, min_prepaid_gas = 120)]))
                .contains("such as `min_prepaid_gas = Gas::from_tgas(120)`")
        );
        assert!(err(none(), quote!(#[flow(unprofiled, budget = Gas::from_tgas(1))])).contains("expected"));
        assert!(err(none(), quote!(#[flow(stored)])).contains("expected"));
        assert!(err(none(), quote!(#[flow(unprofiled, unprofiled)])).contains("expected"));
        assert!(err(none(), quote!(#[flow(unprofiled)] #[flow(unprofiled)])).contains("one `#[flow(..)]`"));
        assert!(err(quote!(gas = "manual"), none()).contains("is now `unprofiled`"));
        assert!(err(quote!(gas = "unprofiled"), none()).contains("is now `unprofiled`"));
        assert!(err(quote!(unprofiled(true)), none()).contains("expected"));
        // How gas is planned isn't in the schema hash: a continuation
        // carries its reservation.
        assert_eq!(super::parse_args(quote!(unprofiled)).unwrap().text, "");
    }

    #[test]
    fn rejects_result_serializer() {
        let item = quote! {
            #[near]
            impl C {
                #[result_serializer(borsh)]
                pub async fn f(&mut self) -> u64 { 1 }
            }
        };
        let err = super::expand(proc_macro2::TokenStream::new(), item).unwrap_err().to_string();
        assert!(err.contains("`#[result_serializer]` is not supported"), "{err}");
    }

    #[test]
    fn requires_near_and_owned_params() {
        let item = quote! { impl C { pub async fn f(&mut self) {} } };
        assert!(super::expand(proc_macro2::TokenStream::new(), item).is_err());
        let item = quote! { #[near] impl C { pub async fn f(&mut self, a: &u64) {} } };
        let err = super::expand(proc_macro2::TokenStream::new(), item).unwrap_err().to_string();
        assert!(err.contains("owned"), "{err}");
    }
}
