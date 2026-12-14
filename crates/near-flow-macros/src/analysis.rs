//! Syntactic analyses over flow bodies.

use std::collections::BTreeSet;

use proc_macro2::{Ident, Span, TokenStream, TokenTree};
use quote::{quote, quote_spanned, ToTokens};
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::visit_mut::{self, VisitMut};
use syn::{Expr, Pat, Stmt, Token};

// ---------------------------------------------------------------------------
// Finding `.await`
// ---------------------------------------------------------------------------

pub struct AwaitFinder {
    found: bool,
}

impl<'ast> Visit<'ast> for AwaitFinder {
    fn visit_expr_await(&mut self, _: &'ast syn::ExprAwait) {
        self.found = true;
    }
    fn visit_expr_closure(&mut self, _: &'ast syn::ExprClosure) {}
    fn visit_expr_async(&mut self, _: &'ast syn::ExprAsync) {}
    fn visit_item(&mut self, _: &'ast syn::Item) {}
}

/// Whether `node` contains an `.await` that belongs to the flow (not one in a
/// nested closure, async block or item).
pub fn contains_await<T: AwaitVisitable>(node: &T) -> bool {
    let mut f = AwaitFinder { found: false };
    node.visit_with(&mut f);
    f.found
}

pub trait AwaitVisitable {
    fn visit_with(&self, f: &mut AwaitFinder);
}
impl AwaitVisitable for Expr {
    fn visit_with(&self, f: &mut AwaitFinder) {
        f.visit_expr(self)
    }
}
impl AwaitVisitable for Stmt {
    fn visit_with(&self, f: &mut AwaitFinder) {
        f.visit_stmt(self)
    }
}
impl AwaitVisitable for syn::Block {
    fn visit_with(&self, f: &mut AwaitFinder) {
        f.visit_block(self)
    }
}

/// Reports `.await`s in positions the lowering doesn't support, with a targeted
/// message.
struct ForbiddenAwaits {
    errors: Vec<syn::Error>,
}

impl ForbiddenAwaits {
    fn check_inside(&mut self, node_has_await: bool, span: Span, msg: &str) {
        if node_has_await {
            self.errors.push(syn::Error::new(span, msg));
        }
    }
}

impl<'ast> Visit<'ast> for ForbiddenAwaits {
    fn visit_expr_closure(&mut self, c: &'ast syn::ExprClosure) {
        self.check_inside(
            contains_await(&*c.body) || matches!(&*c.body, Expr::Async(_)),
            c.span(),
            "near-flow: `.await` inside a closure is not supported in a flow",
        );
    }
    fn visit_expr_async(&mut self, a: &'ast syn::ExprAsync) {
        self.errors.push(syn::Error::new(
            a.span(),
            "near-flow: async blocks are not supported in a flow; `.await` calls directly",
        ));
    }
    fn visit_expr_while(&mut self, w: &'ast syn::ExprWhile) {
        self.check_inside(
            contains_await(&*w.cond),
            w.cond.span(),
            "near-flow: `.await` in a loop condition is not supported; await in the body",
        );
        visit::visit_expr_while(self, w);
    }
    fn visit_expr_for_loop(&mut self, l: &'ast syn::ExprForLoop) {
        self.check_inside(
            contains_await(&*l.expr),
            l.expr.span(),
            "near-flow: `.await` in what a `for` loop iterates over is not supported; await before the loop",
        );
        visit::visit_expr_for_loop(self, l);
    }
    fn visit_arm(&mut self, arm: &'ast syn::Arm) {
        if let Some((_, guard)) = &arm.guard {
            self.check_inside(
                contains_await(&**guard),
                guard.span(),
                "near-flow: `.await` in a match guard is not supported; await before the `match`",
            );
        }
        visit::visit_arm(self, arm);
    }
    fn visit_expr_binary(&mut self, b: &'ast syn::ExprBinary) {
        if matches!(b.op, syn::BinOp::And(_) | syn::BinOp::Or(_)) {
            self.check_inside(
                contains_await(&*b.right),
                b.right.span(),
                "near-flow: `.await` on the right of `&&`/`||` is conditional and not supported; \
                 bind it with `let` first",
            );
        }
        visit::visit_expr_binary(self, b);
    }
    fn visit_item(&mut self, _: &'ast syn::Item) {}
}

pub fn check_forbidden(block: &syn::Block) -> Result<(), syn::Error> {
    let mut v = ForbiddenAwaits { errors: Vec::new() };
    v.visit_block(block);
    combine(v.errors)
}

pub fn combine(errors: Vec<syn::Error>) -> Result<(), syn::Error> {
    let mut it = errors.into_iter();
    match it.next() {
        None => Ok(()),
        Some(mut first) => {
            for e in it {
                first.combine(e);
            }
            Err(first)
        }
    }
}

// ---------------------------------------------------------------------------
// Hoisting the first unconditional `.await` out of a statement
// ---------------------------------------------------------------------------

/// Finds the first `.await` that is evaluated unconditionally by `stmt`,
/// replaces it with `placeholder` and returns the awaited operand.
///
/// The call builder is moved ahead of the operands written before it: the
/// lowered code builds the call, awaits it, and only then evaluates them. So
/// the only operands allowed before an `.await` in its statement are locals,
/// literals and references to them, which the call builder doesn't name: their
/// value is then the same either side (`f(n, call(bump(&mut n)).await)` would
/// see the bumped `n`). Anything else (`foo(a(), call.await)`) would have to
/// run in the previous step, so it is reported in `blocked`.
pub fn hoist_stmt(stmt: &mut Stmt, placeholder: &Ident, blocked: &mut Option<syn::Error>) -> Option<Expr> {
    let mut h = Hoister { ph: placeholder, blocked, deferred: Uses::default() };
    match stmt {
        Stmt::Local(local) => local.init.as_mut().and_then(|init| h.expr(&mut init.expr)),
        Stmt::Expr(e, _) => h.expr(e),
        Stmt::Item(_) | Stmt::Macro(_) => None,
    }
}

/// Side-effect-free and independent of `self`: a local, a literal, or a
/// reference to one.
fn is_pure(e: &Expr) -> bool {
    match e {
        Expr::Path(p) => !p.path.is_ident("self"),
        Expr::Lit(_) => true,
        Expr::Reference(r) => is_pure(&r.expr),
        Expr::Paren(p) => is_pure(&p.expr),
        Expr::Group(g) => is_pure(&g.expr),
        _ => false,
    }
}

struct Hoister<'a> {
    ph: &'a Ident,
    blocked: &'a mut Option<syn::Error>,
    /// The names in the operands the call builder is moved ahead of.
    deferred: Uses,
}

impl Hoister<'_> {
    /// Operands evaluated in order: the first one containing an `.await` is
    /// descended into, provided everything before it is pure.
    fn in_order<'e>(&mut self, children: impl IntoIterator<Item = &'e mut Expr>) -> Option<Expr> {
        let mut before_is_pure = true;
        for child in children {
            if contains_await(&*child) {
                if !before_is_pure {
                    *self.blocked = Some(syn::Error::new(
                        child.span(),
                        "near-flow: only the call builder may be evaluated before an `.await` in its \
                         statement; an earlier operand here would have to run in the previous step. \
                         Bind it (or the awaited result) with `let` first",
                    ));
                    return None;
                }
                return self.expr(child);
            }
            before_is_pure &= is_pure(child);
            self.deferred.visit_expr(child);
        }
        None
    }

    fn expr(&mut self, e: &mut Expr) -> Option<Expr> {
        match e {
            Expr::Await(a) => {
                if contains_await(&*a.base) {
                    return self.expr(&mut a.base);
                }
                let base = (*a.base).clone();
                let mut named = Uses::default();
                named.visit_expr(&base);
                if let Some(name) = named.names.intersection(&self.deferred.names).next() {
                    *self.blocked = Some(syn::Error::new(
                        base.span(),
                        format!(
                            "near-flow: `{name}` is read before this `.await` in its statement, but its call \
                             runs first, so it must not name `{name}`. Bind the awaited result with `let` first"
                        ),
                    ));
                    return None;
                }
                let ph = self.ph;
                *e = syn::parse_quote_spanned!(base.span()=> #ph);
                Some(base)
            }
            // Only the condition / scrutinee is evaluated unconditionally.
            Expr::If(i) => self.expr(&mut i.cond),
            Expr::Match(m) => self.expr(&mut m.expr),
            Expr::Let(l) => self.expr(&mut l.expr),
            Expr::ForLoop(f) => self.expr(&mut f.expr),
            Expr::Binary(b) => {
                if matches!(b.op, syn::BinOp::And(_) | syn::BinOp::Or(_)) {
                    self.expr(&mut b.left)
                } else {
                    self.in_order([&mut *b.left, &mut *b.right])
                }
            }
            Expr::Array(a) => self.in_order(a.elems.iter_mut()),
            Expr::Tuple(t) => self.in_order(t.elems.iter_mut()),
            Expr::Assign(a) => self.expr(&mut a.right),
            Expr::Call(c) => self.in_order(std::iter::once(&mut *c.func).chain(c.args.iter_mut())),
            Expr::MethodCall(m) => self.in_order(std::iter::once(&mut *m.receiver).chain(m.args.iter_mut())),
            Expr::Cast(c) => self.expr(&mut c.expr),
            Expr::Field(f) => self.expr(&mut f.base),
            Expr::Group(g) => self.expr(&mut g.expr),
            Expr::Paren(p) => self.expr(&mut p.expr),
            Expr::Index(i) => self.in_order([&mut *i.expr, &mut *i.index]),
            Expr::Range(r) => {
                let (start, end) = (r.start.as_deref_mut(), r.end.as_deref_mut());
                self.in_order(start.into_iter().chain(end))
            }
            Expr::Reference(r) => self.expr(&mut r.expr),
            Expr::Repeat(r) => self.expr(&mut r.expr),
            Expr::Return(r) => r.expr.as_mut().and_then(|e| self.expr(e)),
            Expr::Break(b) => b.expr.as_mut().and_then(|e| self.expr(e)),
            Expr::Struct(s) => {
                let rest = s.rest.as_deref_mut();
                self.in_order(s.fields.iter_mut().map(|f| &mut f.expr).chain(rest))
            }
            Expr::Try(t) => self.expr(&mut t.expr),
            Expr::Unary(u) => self.expr(&mut u.expr),
            // Blocks, loops, closures, async blocks and the like are not
            // unconditional positions (blocks are handled as splits).
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Identifier uses (syntactic liveness)
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct Uses {
    pub names: BTreeSet<String>,
}

impl Uses {
    fn add_tokens(&mut self, tokens: TokenStream) {
        for tt in tokens {
            match tt {
                TokenTree::Ident(i) => {
                    self.names.insert(i.to_string());
                }
                TokenTree::Group(g) => self.add_tokens(g.stream()),
                TokenTree::Literal(l) => self.add_format_args(&l.to_string()),
                TokenTree::Punct(_) => {}
            }
        }
    }

    /// Inline format arguments: `"{amount}"`, `"{user:?}"`.
    fn add_format_args(&mut self, lit: &str) {
        if !lit.starts_with('"') && !lit.starts_with('r') {
            return;
        }
        let bytes = lit.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'{' {
                if bytes.get(i + 1) == Some(&b'{') {
                    i += 2;
                    continue;
                }
                let start = i + 1;
                let mut j = start;
                while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                    j += 1;
                }
                if j > start {
                    self.names.insert(lit[start..j].to_owned());
                }
                i = j;
            } else {
                i += 1;
            }
        }
    }
}

impl<'ast> Visit<'ast> for Uses {
    fn visit_expr_path(&mut self, p: &'ast syn::ExprPath) {
        if p.qself.is_none() && p.path.leading_colon.is_none() && p.path.segments.len() == 1 {
            self.names.insert(p.path.segments[0].ident.to_string());
        }
        visit::visit_expr_path(self, p);
    }
    fn visit_macro(&mut self, m: &'ast syn::Macro) {
        self.add_tokens(m.tokens.clone());
    }
    fn visit_item(&mut self, _: &'ast syn::Item) {}
}

/// The names live before `stmts`, given those live after them (`live_out`):
/// a backward pass, `live = uses(s) ∪ (live − bound(s))`. Only a `let` of
/// `stmts` itself rebinds a name for the rest of them; any use counts, even
/// one a nested binding shadows, so the result may name more than is live
/// but never less. A local moved before an `.await` and bound again after
/// it is not live across it.
pub fn live_before(stmts: &[Stmt], live_out: &BTreeSet<String>) -> BTreeSet<String> {
    let mut live = live_out.clone();
    for s in stmts.iter().rev() {
        if let Stmt::Local(l) = s {
            for b in pattern_bindings(&l.pat) {
                live.remove(&b.ident.to_string());
            }
        }
        let mut u = Uses { names: std::mem::take(&mut live) };
        u.visit_stmt(s);
        live = u.names;
    }
    live
}

// ---------------------------------------------------------------------------
// Pattern bindings
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Binding {
    pub ident: Ident,
    pub mutable: bool,
}

/// Variables bound by a pattern. Identifiers that start with an uppercase
/// letter are treated as constants or unit variants (as rustc's naming lints
/// assume).
pub fn pattern_bindings(pat: &Pat) -> Vec<Binding> {
    let mut out = Vec::new();
    collect_pat(pat, &mut out);
    out
}

fn collect_pat(pat: &Pat, out: &mut Vec<Binding>) {
    match pat {
        Pat::Ident(p) => {
            let name = p.ident.to_string();
            let looks_const = name.chars().next().is_some_and(|c| c.is_uppercase());
            if !looks_const || p.subpat.is_some() || p.mutability.is_some() || p.by_ref.is_some() {
                out.push(Binding { ident: p.ident.clone(), mutable: p.mutability.is_some() });
            }
            if let Some((_, sub)) = &p.subpat {
                collect_pat(sub, out);
            }
        }
        Pat::Type(p) => collect_pat(&p.pat, out),
        Pat::Tuple(p) => p.elems.iter().for_each(|e| collect_pat(e, out)),
        Pat::TupleStruct(p) => p.elems.iter().for_each(|e| collect_pat(e, out)),
        Pat::Struct(p) => p.fields.iter().for_each(|f| collect_pat(&f.pat, out)),
        Pat::Slice(p) => p.elems.iter().for_each(|e| collect_pat(e, out)),
        Pat::Reference(p) => collect_pat(&p.pat, out),
        Pat::Paren(p) => collect_pat(&p.pat, out),
        Pat::Or(p) => {
            if let Some(first) = p.cases.first() {
                collect_pat(first, out);
            }
        }
        _ => {}
    }
}

/// Bindings introduced by `let` expressions in an `if` condition
/// (`if let Some(x) = .. && let Ok(y) = ..`).
pub fn cond_bindings(cond: &Expr) -> Vec<Binding> {
    match cond {
        Expr::Let(l) => pattern_bindings(&l.pat),
        Expr::Binary(b) if matches!(b.op, syn::BinOp::And(_)) => {
            let mut v = cond_bindings(&b.left);
            v.extend(cond_bindings(&b.right));
            v
        }
        Expr::Paren(p) => cond_bindings(&p.expr),
        _ => Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Rewriting `return` and `?` for the generated step function
// ---------------------------------------------------------------------------

/// Rewrites user code so that `return e` and `e?` exit the generated step
/// function with `Exit::Return(..)`, and `return call.forward()` becomes a
/// tail call. Closures, async blocks and nested items keep their own
/// `return`/`?`.
pub struct Rewriter {
    /// The flow's success type, for type-checking `.forward()`.
    pub ok_ty: TokenStream,
    /// The flow's exit locations (kind, `file:line`), shared by every copy of
    /// the rewriter. An exit's index in this table travels in `FlowOutcome`
    /// so traces can name the line a flow ended on.
    pub exits: Exits,
    /// The segment being lowered, set by the lowerer.
    pub segment: std::rc::Rc<std::cell::Cell<u16>>,
    /// Lowered loops enclosing the code being rewritten, innermost last.
    pub loops: std::rc::Rc<std::cell::RefCell<Vec<LoopTarget>>>,
    /// `break`/`continue` jumps rewritten: (segment, join label).
    pub jumps: std::rc::Rc<std::cell::RefCell<Vec<(u16, usize)>>>,
    /// Ordinary loops entered inside the expression being rewritten: an
    /// unlabeled `break`/`continue` there is theirs.
    plain_loops: usize,
    /// Per segment containing a `.forward()` exit: what the plan reads from
    /// each call.
    pub forwards:
        std::rc::Rc<std::cell::RefCell<std::collections::BTreeMap<u16, Vec<crate::call_sites::CallSite>>>>,
}

pub type Exits = std::rc::Rc<std::cell::RefCell<Vec<(String, String)>>>;

/// `file:line` of a span, for trace lines.
pub fn location(span: Span) -> String {
    format!("{}:{}", span.file(), span.start().line)
}

impl Rewriter {
    pub fn new(ok_ty: TokenStream) -> Self {
        Rewriter {
            ok_ty,
            exits: Exits::default(),
            segment: Default::default(),
            loops: Default::default(),
            jumps: Default::default(),
            plain_loops: 0,
            forwards: Default::default(),
        }
    }

    fn copy(&self) -> Self {
        Rewriter {
            ok_ty: self.ok_ty.clone(),
            exits: self.exits.clone(),
            segment: self.segment.clone(),
            loops: self.loops.clone(),
            jumps: self.jumps.clone(),
            plain_loops: 0,
            forwards: self.forwards.clone(),
        }
    }

    /// Index of an exit in the table (deduplicated, so both lowering passes
    /// agree).
    pub fn exit_index(&self, kind: &str, span: Span) -> u16 {
        let entry = (kind.to_owned(), location(span));
        let mut exits = self.exits.borrow_mut();
        let i = exits.iter().position(|e| *e == entry).unwrap_or_else(|| {
            exits.push(entry);
            exits.len() - 1
        });
        u16::try_from(i).expect("near-flow: too many exits")
    }
}

impl Rewriter {
    pub fn exit_return(&self, value: TokenStream, span: Span, kind: &str) -> TokenStream {
        let exit = self.exit_index(kind, span);
        quote_spanned!(span=> return ::near_flow::__private::returning(#value, #exit))
    }

    /// `return <expr>` in the step function for the flow's final value.
    pub fn tail_return(&self, mut value: Expr) -> TokenStream {
        if let Some(fwd) = self.forward_target(&value) {
            return fwd;
        }
        self.rw_expr(&mut value);
        self.exit_return(value.to_token_stream(), value.span(), "tail")
    }

    fn forward_target(&self, value: &Expr) -> Option<TokenStream> {
        let Expr::MethodCall(m) = value else { return None };
        if !is_forward(m) {
            return None;
        }
        let call = crate::call_sites::call_site(&m.receiver);
        self.forwards.borrow_mut().entry(self.segment.get()).or_default().push(call);
        let mut value = value.clone();
        if let Expr::MethodCall(m) = &mut value {
            self.rw_expr(&mut m.receiver);
        }
        let ok_ty = &self.ok_ty;
        let span = value.span();
        let exit = self.exit_index("forward", span);
        Some(quote_spanned! {span=>
            return ::near_flow::__private::forwarding(
                ::near_flow::__private::forward_pending::<#ok_ty>(#value),
                #exit,
            )
        })
    }

    fn rewrite_macro(&self, mac: &mut syn::Macro) {
        let has_target = mac.tokens.clone().into_iter().any(|tt| {
            fn any(tt: &TokenTree) -> bool {
                match tt {
                    TokenTree::Punct(p) => p.as_char() == '?',
                    TokenTree::Ident(i) => i == "return",
                    TokenTree::Group(g) => g.stream().into_iter().any(|t| any(&t)),
                    TokenTree::Literal(_) => false,
                }
            }
            any(&tt)
        });
        if !has_target {
            return;
        }
        let parser = Punctuated::<Expr, Token![,]>::parse_terminated;
        if let Ok(mut args) = syn::parse::Parser::parse2(parser, mac.tokens.clone()) {
            for a in args.iter_mut() {
                self.rw_expr(a);
            }
            mac.tokens = args.to_token_stream();
        }
    }
}

/// `<call>.forward()`: the flow's own syntax for a tail call.
fn is_forward(m: &syn::ExprMethodCall) -> bool {
    m.method == "forward" && m.args.is_empty()
}

/// Replaces each `.forward()` in what it visits, none of which is a flow's
/// tail, with a compile error: a forward elsewhere would build a call that
/// nothing schedules.
struct StrayForwards;

impl VisitMut for StrayForwards {
    fn visit_expr_mut(&mut self, e: &mut Expr) {
        match e {
            Expr::MethodCall(m) if is_forward(m) => {
                *e = Expr::Verbatim(quote_spanned! {m.method.span()=>
                    ::core::compile_error!(
                        "near-flow: `.forward()` ends the flow, so it must be returned: `return call.forward()`. \
                         A `forward` method of another type is called as `Type::forward(x)` in a flow"
                    )
                });
            }
            _ => visit_mut::visit_expr_mut(self, e),
        }
    }

    fn visit_item_mut(&mut self, _: &mut syn::Item) {}
}

impl VisitMut for Rewriter {
    fn visit_expr_mut(&mut self, e: &mut Expr) {
        match e {
            // A tail `.forward()` was taken before its value is visited.
            Expr::MethodCall(m) if is_forward(m) => StrayForwards.visit_expr_mut(e),
            Expr::Closure(c) => StrayForwards.visit_expr_mut(&mut c.body),
            Expr::Async(_) => {}
            Expr::Return(r) => {
                let span = r.span();
                if let Some(v) = &r.expr {
                    if let Some(fwd) = self.forward_target(v) {
                        *e = Expr::Verbatim(fwd);
                        return;
                    }
                }
                let value = match r.expr.as_mut() {
                    Some(v) => {
                        self.visit_expr_mut(v);
                        v.to_token_stream()
                    }
                    None => quote!(()),
                };
                *e = Expr::Verbatim(self.exit_return(value, span, "return"));
            }
            Expr::Try(t) => {
                self.visit_expr_mut(&mut t.expr);
                let inner = &t.expr;
                let span = t.question_token.span;
                let exit = self.exit_index("?", span);
                *e = Expr::Verbatim(quote_spanned! {span=>
                    match ::near_flow::__private::FlowTry::branch(#inner) {
                        ::core::ops::ControlFlow::Continue(__flow_v) => __flow_v,
                        ::core::ops::ControlFlow::Break(__flow_r) => {
                            return ::near_flow::__private::returning(
                                ::near_flow::__private::FlowFromResidual::from_residual(__flow_r),
                                #exit,
                            )
                        }
                    }
                });
            }
            Expr::Macro(m) => self.rewrite_macro(&mut m.mac),
            Expr::ForLoop(_) | Expr::While(_) | Expr::Loop(_) => {
                self.plain_loops += 1;
                visit_mut::visit_expr_mut(self, e);
                self.plain_loops -= 1;
            }
            Expr::Continue(c) => {
                if let Some(t) = self.loop_target(c.label.as_ref()) {
                    self.jumps.borrow_mut().push((self.segment.get(), t.head_label));
                    *e = Expr::Verbatim(t.continue_code);
                }
            }
            Expr::Break(b) => {
                if let Some(t) = self.loop_target(b.label.as_ref()) {
                    let value = match b.expr.as_mut() {
                        Some(v) => {
                            self.visit_expr_mut(v);
                            v.to_token_stream()
                        }
                        None => quote!(()),
                    };
                    self.jumps.borrow_mut().push((self.segment.get(), t.exit_label));
                    let code = t.break_code;
                    *e = Expr::Verbatim(quote!({
                        let __flow_break_value = #value;
                        #code
                    }));
                }
            }
            _ => visit_mut::visit_expr_mut(self, e),
        }
    }

    fn visit_stmt_macro_mut(&mut self, m: &mut syn::StmtMacro) {
        self.rewrite_macro(&mut m.mac);
    }

    fn visit_item_mut(&mut self, _: &mut syn::Item) {}
}

/// A loop the lowering split into segments: `break` and `continue` become
/// jumps to its exit and head.
#[derive(Clone)]
pub struct LoopTarget {
    pub label: Option<String>,
    pub head_label: usize,
    pub exit_label: usize,
    pub continue_code: TokenStream,
    /// Jumps to the exit with `__flow_break_value`.
    pub break_code: TokenStream,
}

impl Rewriter {
    fn loop_target(&self, label: Option<&syn::Lifetime>) -> Option<LoopTarget> {
        let loops = self.loops.borrow();
        match label {
            Some(l) => loops.iter().rev().find(|t| t.label.as_deref() == Some(&l.ident.to_string())).cloned(),
            None if self.plain_loops == 0 => loops.last().cloned(),
            None => None,
        }
    }

    fn rw_expr(&self, e: &mut Expr) {
        let mut r = self.copy();
        VisitMut::visit_expr_mut(&mut r, e);
    }

    pub fn rewrite_expr(&self, mut e: Expr) -> Expr {
        self.rw_expr(&mut e);
        e
    }

    pub fn rewrite_stmt(&self, mut s: Stmt) -> Stmt {
        let mut r = self.copy();
        VisitMut::visit_stmt_mut(&mut r, &mut s);
        s
    }
}
