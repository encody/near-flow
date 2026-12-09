//! Where a flow creates cross-contract calls: the calls an `.await` waits
//! for, a `join_at_most`'s bound, and `.detach()` sites, with what the plan
//! reads from each call's chain to size it (ADR 0002 C). Settings on them
//! are runtime values: profiling records gas settings (ADR 0007), and a
//! size setting can only lower what the plan charged.

use syn::punctuated::Punctuated;
use syn::visit::Visit;
use syn::{Expr, Token};

/// What the plan reads from a call's builder chain: what bounds the sizes
/// it charges.
#[derive(Clone, Debug, Default)]
pub struct CallSite {
    /// The `#[near_flow::ext]` method it calls, when written in the chain.
    pub ext: Option<ExtMethod>,
    /// `.raw()`: the result isn't decoded, so its type's bound doesn't apply.
    pub raw: bool,
}

/// `module::ext_awaitable(..).method(..)`.
#[derive(Clone, Debug)]
pub struct ExtMethod {
    pub module: syn::Path,
    pub method: syn::Ident,
}

impl ExtMethod {
    /// The method's `CallBounds`, which `#[near_flow::ext]` generates.
    pub fn bounds(&self) -> proc_macro2::TokenStream {
        let (module, method) = (&self.module, &self.method);
        quote::quote!(#module::__flow_bounds::#method())
    }
}

/// `module::ext_awaitable(..)`: `module`.
fn ext_module(e: &Expr) -> Option<syn::Path> {
    let Expr::Call(call) = e else { return None };
    let Expr::Path(f) = &*call.func else { return None };
    let mut path = f.path.clone();
    if path.segments.last()?.ident != "ext_awaitable" || path.segments.len() < 2 {
        return None;
    }
    path.segments.pop();
    path.segments.pop_punct();
    Some(path)
}

/// Whether `m` configures the call rather than being the callee's own
/// method: a method called on the interface's constructor
/// (`ext_svc::ext_awaitable(acc).raw(..)`) is the callee's, whatever its name.
fn configures(m: &syn::ExprMethodCall) -> bool {
    !matches!(&*m.receiver, Expr::Call(_))
}

pub fn call_site(call: &Expr) -> CallSite {
    let mut out = CallSite::default();
    let mut e = call;
    loop {
        match e {
            Expr::MethodCall(m) => {
                out.raw |= m.method == "raw" && configures(m);
                if let Some(module) = ext_module(&m.receiver) {
                    out.ext = Some(ExtMethod { module, method: m.method.clone() });
                }
                e = &m.receiver;
            }
            Expr::Paren(p) => e = &p.expr,
            Expr::Group(g) => e = &g.expr,
            _ => return out,
        }
    }
}

/// What the plan sees of the calls a `join_at_most` joins: their interface
/// method, as for any other call.
pub fn join_call(operand: &Expr) -> CallSite {
    CallSite { ext: sole_ext_call(operand), raw: contains_raw(operand) }
}

/// The one `#[near_flow::ext]` call written anywhere in `operand` (in a
/// `join_at_most`'s iterator, say), when there is exactly one.
fn sole_ext_call(operand: &Expr) -> Option<ExtMethod> {
    struct Finder(Vec<Expr>);
    impl<'ast> Visit<'ast> for Finder {
        fn visit_expr_method_call(&mut self, m: &'ast syn::ExprMethodCall) {
            if ext_module(&m.receiver).is_some() {
                self.0.push(Expr::MethodCall(m.clone()));
            }
            syn::visit::visit_expr_method_call(self, m);
        }
    }
    let mut finder = Finder(Vec::new());
    finder.visit_expr(operand);
    match finder.0.as_slice() {
        [one] => call_site(one).ext,
        _ => None,
    }
}

fn contains_raw(e: &Expr) -> bool {
    struct Finder(bool);
    impl<'ast> Visit<'ast> for Finder {
        fn visit_expr_method_call(&mut self, m: &'ast syn::ExprMethodCall) {
            self.0 |= m.method == "raw" && configures(m);
            syn::visit::visit_expr_method_call(self, m);
        }
    }
    let mut f = Finder(false);
    f.visit_expr(e);
    f.0
}

/// The bound `N` of an awaited `join_at_most::<N, _>(..)`: `None` for other
/// operands, an error when `N` isn't written.
pub fn join_at_most_bound(operand: &Expr) -> Option<syn::Result<Expr>> {
    let Expr::Call(call) = operand else { return None };
    let Expr::Path(path) = &*call.func else { return None };
    let last = path.path.segments.last()?;
    if last.ident != "join_at_most" {
        return None;
    }
    let bound = match &last.arguments {
        syn::PathArguments::AngleBracketed(args) => args.args.first().and_then(|a| match a {
            syn::GenericArgument::Const(e) => Some(e.clone()),
            syn::GenericArgument::Type(syn::Type::Path(t)) => Some(Expr::Path(syn::ExprPath {
                attrs: Vec::new(),
                qself: t.qself.clone(),
                path: t.path.clone(),
            })),
            _ => None,
        }),
        _ => None,
    };
    Some(bound.ok_or_else(|| {
        syn::Error::new_spanned(
            &call.func,
            "near-flow: write `join_at_most`'s bound in the call: `join_at_most::<N, _>(..)`",
        )
    }))
}

/// The calls an awaited operand schedules: the arguments of `join!(..)`, or
/// the operand itself.
pub fn awaited_calls(operand: &Expr) -> Vec<Expr> {
    if let Expr::Macro(m) = operand {
        if m.mac.path.segments.last().is_some_and(|s| s.ident == "join") {
            if let Ok(args) = m.mac.parse_body_with(Punctuated::<Expr, Token![,]>::parse_terminated) {
                return args.into_iter().collect();
            }
        }
    }
    vec![operand.clone()]
}

/// `.detach()` calls found by `visit`, in source order.
pub fn detached_calls(visit: impl FnOnce(&mut DetachFinder)) -> Vec<CallSite> {
    let mut finder = DetachFinder(Vec::new());
    visit(&mut finder);
    finder.0
}

pub struct DetachFinder(Vec<CallSite>);

impl<'ast> Visit<'ast> for DetachFinder {
    fn visit_expr_method_call(&mut self, m: &'ast syn::ExprMethodCall) {
        syn::visit::visit_expr_method_call(self, m);
        if m.method == "detach" && m.args.is_empty() {
            self.0.push(call_site(&m.receiver));
        }
    }
}
