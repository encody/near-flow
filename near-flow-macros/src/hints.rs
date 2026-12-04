//! Gas settings written at the cost site: `.gas_hint(..)` (a floor) and
//! `.gas_override(..)` (an exact value) on a call, and
//! `near_flow::gas_hint!(..)` / `near_flow::gas_override!(..)` statements for
//! a step's own receipt.

use syn::punctuated::Punctuated;
use syn::visit::Visit;
use syn::{Expr, Stmt, Token};

/// A call's gas settings, from its builder chain.
#[derive(Clone, Debug, Default)]
pub struct CallGas {
    pub hint: Option<Expr>,
    pub exact: Option<Expr>,
    /// `.gas(..)`: near-sdk's static gas, which the reservation must cover.
    pub fixed: Option<Expr>,
}

impl CallGas {
    pub fn is_set(&self) -> bool {
        self.hint.is_some() || self.exact.is_some()
    }
}

/// A call's gas setting methods.
enum Setting {
    Hint,
    Exact,
    Fixed,
}

fn setting(m: &syn::ExprMethodCall) -> Option<Setting> {
    match m.method.to_string().as_str() {
        "gas_hint" => Some(Setting::Hint),
        "gas_override" => Some(Setting::Exact),
        "gas" => Some(Setting::Fixed),
        _ => None,
    }
}

pub fn call_gas(call: &Expr) -> CallGas {
    let mut out = CallGas::default();
    let mut e = call;
    loop {
        match e {
            Expr::MethodCall(m) => {
                let slot = match setting(m) {
                    Some(Setting::Hint) => Some(&mut out.hint),
                    Some(Setting::Exact) => Some(&mut out.exact),
                    Some(Setting::Fixed) => Some(&mut out.fixed),
                    None => None,
                };
                if let (Some(slot), Some(arg)) = (slot, m.args.first()) {
                    // The outermost setting wins, as at run time.
                    slot.get_or_insert_with(|| arg.clone());
                }
                e = &m.receiver;
            }
            Expr::Paren(p) => e = &p.expr,
            Expr::Group(g) => e = &g.expr,
            _ => return out,
        }
    }
}

/// The gas settings on the call a `join_at_most` is built from: the
/// outermost call chain in its operand that has any, as for any other call.
pub fn join_item_gas(operand: &Expr) -> CallGas {
    struct Finder(Option<CallGas>);
    impl<'ast> Visit<'ast> for Finder {
        fn visit_expr_method_call(&mut self, m: &'ast syn::ExprMethodCall) {
            if self.0.is_none() && setting(m).is_some() {
                self.0 = Some(call_gas(&Expr::MethodCall(m.clone())));
                return;
            }
            syn::visit::visit_expr_method_call(self, m);
        }
    }
    let mut finder = Finder(None);
    finder.visit_expr(operand);
    finder.0.unwrap_or_default()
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

pub enum StepSetting {
    Hint(Expr),
    Exact(Expr),
}

/// A `gas_hint!(..)` or `gas_override!(..)` statement.
pub fn statement_gas(stmt: &Stmt) -> Option<syn::Result<StepSetting>> {
    let mac = match stmt {
        Stmt::Macro(m) => &m.mac,
        Stmt::Expr(Expr::Macro(m), _) => &m.mac,
        _ => return None,
    };
    let name = mac.path.segments.last()?.ident.to_string();
    let wrap: fn(Expr) -> StepSetting = match name.as_str() {
        "gas_hint" => StepSetting::Hint,
        "gas_override" => StepSetting::Exact,
        _ => return None,
    };
    Some(mac.parse_body::<Expr>().map(wrap))
}

/// `.detach()` calls found by `visit`, in source order.
pub fn detached_calls(visit: impl FnOnce(&mut DetachFinder)) -> Vec<CallGas> {
    let mut finder = DetachFinder(Vec::new());
    visit(&mut finder);
    finder.0
}

pub struct DetachFinder(Vec<CallGas>);

impl<'ast> Visit<'ast> for DetachFinder {
    fn visit_expr_method_call(&mut self, m: &'ast syn::ExprMethodCall) {
        syn::visit::visit_expr_method_call(self, m);
        if m.method == "detach" && m.args.is_empty() {
            self.0.push(call_gas(&m.receiver));
        }
    }
}
