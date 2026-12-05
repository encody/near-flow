//! Gas settings written at the cost site: `.gas_hint(..)` (a floor) and
//! `.gas_override(..)` (an exact value) on a call, and
//! `near_flow::gas_hint!(..)` / `near_flow::gas_override!(..)` statements for
//! a step's own receipt.

use std::collections::BTreeSet;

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
    /// Whether a setting stands in for a measurement: `.gas(..)` counts too,
    /// since the plan reserves it.
    pub fn is_set(&self) -> bool {
        self.hint.is_some() || self.exact.is_some() || self.fixed.is_some()
    }

    pub fn exprs(&self) -> impl Iterator<Item = &Expr> {
        [&self.hint, &self.exact, &self.fixed].into_iter().flatten()
    }
}

/// A call's gas setting methods.
enum Setting {
    Hint,
    Exact,
    Fixed,
}

/// The setting `m` makes, if any. A method called on the interface's
/// constructor (`ext_meter::ext_awaitable(acc).gas(..)`) is the callee's
/// own method, whatever its name: settings come after it.
fn setting(m: &syn::ExprMethodCall) -> Option<Setting> {
    if matches!(&*m.receiver, Expr::Call(_)) {
        return None;
    }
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

/// The gas settings on the calls a `join_at_most` joins: those on the call
/// a closure in its operand returns (`ids.map(|id| svc.get(id).gas_hint(G))`),
/// or on a call chain written outside closures. Other chains in a closure (a
/// `.filter(|c| c.gas() > 0)`) aren't the joined call.
pub fn join_item_gas(operand: &Expr) -> CallGas {
    struct Finder {
        found: Option<CallGas>,
        closures: usize,
    }
    impl<'ast> Visit<'ast> for Finder {
        fn visit_expr_closure(&mut self, c: &'ast syn::ExprClosure) {
            let gas = call_gas(tail(&c.body));
            if self.found.is_none() && gas.is_set() {
                self.found = Some(gas);
            }
            self.closures += 1;
            syn::visit::visit_expr_closure(self, c);
            self.closures -= 1;
        }
        fn visit_expr_method_call(&mut self, m: &'ast syn::ExprMethodCall) {
            if self.found.is_none() && self.closures == 0 && setting(m).is_some() {
                self.found = Some(call_gas(&Expr::MethodCall(m.clone())));
                return;
            }
            syn::visit::visit_expr_method_call(self, m);
        }
    }
    let mut finder = Finder { found: None, closures: 0 };
    finder.visit_expr(operand);
    finder.found.unwrap_or_default()
}

/// The value an expression ends with: a block's tail.
fn tail(e: &Expr) -> &Expr {
    match e {
        Expr::Block(b) => match b.block.stmts.last() {
            Some(Stmt::Expr(e, None)) => tail(e),
            _ => e,
        },
        _ => e,
    }
}

/// An error for a gas setting that uses one of `runtime`, the flow's own
/// bindings: settings are planned into constants, where those don't exist.
pub fn runtime_use(setting: &Expr, runtime: &BTreeSet<String>) -> Option<syn::Error> {
    let uses = crate::analysis::uses_in_stmts(&[Stmt::Expr(setting.clone(), None)]);
    let name = uses.intersection(runtime).next()?;
    Some(syn::Error::new_spanned(
        setting,
        format!(
            "near-flow: gas settings are planned at compile time, so this one can't use `{name}`, \
             a value the flow has only at run time; write a constant (for `join_at_most`, the most \
             any of its calls needs)"
        ),
    ))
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
