//! Where a flow creates cross-contract calls: the calls an `.await` waits
//! for, a `join_at_most`'s bound, and `.detach()` sites. Gas settings on
//! them are runtime values: profiling records them (ADR 0002 B).

use syn::punctuated::Punctuated;
use syn::visit::Visit;
use syn::{Expr, Token};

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

/// How many `.detach()` calls `visit` finds.
pub fn detach_sites(visit: impl FnOnce(&mut DetachFinder)) -> usize {
    let mut finder = DetachFinder(0);
    visit(&mut finder);
    finder.0
}

pub struct DetachFinder(usize);

impl<'ast> Visit<'ast> for DetachFinder {
    fn visit_expr_method_call(&mut self, m: &'ast syn::ExprMethodCall) {
        syn::visit::visit_expr_method_call(self, m);
        if m.method == "detach" && m.args.is_empty() {
            self.0 += 1;
        }
    }
}
