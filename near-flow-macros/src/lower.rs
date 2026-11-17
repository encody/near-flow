//! Lowering a flow body into steps.
//!
//! The body is split at every `.await` into *segments*. A segment is a match
//! arm of one generated step function; it starts by restoring its captured
//! locals and ends with a terminator:
//!
//! * `.await`: evaluate the awaited operand, stash the locals that live across
//!   it and exit with `Exit::Await` (a receipt boundary);
//! * a jump to a *join* segment where branches that awaited rejoin (in the
//!   same receipt, so code after an `if`/`match` is never duplicated);
//! * `Exit::Return` / `Exit::Forward` for the flow's result.
//!
//! All segments live in one function body, so a captured local's type,
//! inferred where it is bound, flows to the segments that restore it through
//! a per-local `Witness`. Segments are numbered so that every binding site
//! precedes, in source order, every segment that restores it.

use std::collections::{BTreeSet, HashSet};

use proc_macro2::{Ident, Span, TokenStream};
use quote::{format_ident, quote, quote_spanned, ToTokens};
use syn::spanned::Spanned;
use syn::{Expr, Pat, Stmt};

use crate::analysis::{
    cond_bindings, contains_await, hoist_stmt, pattern_bindings, uses_in_stmts, Binding, Rewriter,
};
use crate::hints::{CallGas, StepSetting};

pub struct Param {
    pub ident: Ident,
    pub mutable: bool,
    pub ty: syn::Type,
}

#[derive(Clone)]
struct Var {
    ident: Ident,
    mutable: bool,
    /// Declared type, when the binding spelled it out (parameters always do).
    ty: Option<syn::Type>,
}

#[derive(Clone, Default)]
struct Scope {
    vars: Vec<usize>,
}

#[allow(clippy::large_enum_variant)]
enum Cont {
    /// The value is the flow's return value.
    Tail,
    /// Bind the value to `bind`, stash `inputs` and jump to join `label`.
    Join { label: usize, bind: Option<(Pat, Vec<usize>)>, inputs: Vec<usize> },
}

pub enum SegmentKind {
    Entry,
    AfterAwait,
    Join,
}

pub struct Segment {
    pub kind: SegmentKind,
    pub inputs: Vec<usize>,
    pub body: TokenStream,
    /// For a segment after an `.await`: where that `.await` is.
    pub location: Option<String>,
}

/// Where control can go from a segment without another receipt boundary in
/// between, other than ending the flow.
#[derive(Clone, Debug, Default)]
pub struct Edges {
    /// Segments resumed after an `.await` in this segment.
    pub awaits: Vec<u16>,
    /// Join segments this segment jumps to (in the same receipt).
    pub joins: Vec<u16>,
    /// Each `.forward()` this segment may end with.
    pub forwards: Vec<CallGas>,
    /// The segment's `gas_hint!` statements.
    pub hints: Vec<Expr>,
    /// The segment's `gas_override!` statements.
    pub overrides: Vec<Expr>,
    /// The calls awaited to resume into this segment.
    pub calls: Vec<CallGas>,
    /// The segment's `.detach()` calls.
    pub detached: Vec<CallGas>,
    /// The segment's code and the `.await` it resumes from, for its layout
    /// hash.
    pub code: String,
}

pub struct Lowered {
    pub segments: Vec<Segment>,
    /// Per segment.
    pub edges: Vec<Edges>,
    /// Witness idents for captured locals and for awaited operands.
    pub witnesses: Vec<Ident>,
    /// `const` declarations for join labels.
    pub join_consts: TokenStream,
    /// Per segment: a stable description of its layout, for the schema hash.
    pub layouts: Vec<String>,
}

struct Lowerer<'a> {
    vars: Vec<Var>,
    captured: HashSet<usize>,
    known_captured: Option<HashSet<usize>>,
    segments: Vec<Option<Segment>>,
    join_labels: Vec<Option<u16>>,
    /// Per segment: awaited successors and join labels jumped to.
    edges: Vec<(Vec<u16>, Vec<usize>)>,
    step_hints: Vec<Vec<Expr>>,
    step_overrides: Vec<Vec<Expr>>,
    operands: Vec<Option<Expr>>,
    detaches: Vec<Vec<CallGas>>,
    current: u16,
    awaits: usize,
    errors: Vec<syn::Error>,
    rw: &'a Rewriter,
    meta: &'a TokenStream,
    /// The contract's default result length cap (`Option<usize>` tokens).
    cap: &'a TokenStream,
}

fn witness(id: usize) -> Ident {
    format_ident!("__flow_w{}", id)
}
fn await_witness(id: usize) -> Ident {
    format_ident!("__flow_aw{}", id)
}
fn placeholder(id: usize) -> Ident {
    format_ident!("__flow_awaited_{}", id)
}
fn join_const(label: usize) -> Ident {
    format_ident!("__FLOW_JOIN_{}", label)
}

impl Scope {
    fn lookup(&self, vars: &[Var], name: &str) -> Option<usize> {
        self.vars.iter().rev().copied().find(|&id| vars[id].ident == name)
    }
}

impl<'a> Lowerer<'a> {
    fn declare(&mut self, b: &Binding, scope: &mut Scope) -> usize {
        let id = self.vars.len();
        self.vars.push(Var { ident: b.ident.clone(), mutable: b.mutable, ty: b.ty.clone() });
        scope.vars.push(id);
        id
    }

    fn declare_all(&mut self, bs: &[Binding], scope: &mut Scope) -> Vec<usize> {
        bs.iter().map(|b| self.declare(b, scope)).collect()
    }

    /// `__flow_wN.bind(&x);` for the given vars that are captured somewhere.
    fn binds(&self, ids: &[usize]) -> TokenStream {
        let Some(known) = &self.known_captured else { return TokenStream::new() };
        let mut out = TokenStream::new();
        for &id in ids {
            if known.contains(&id) {
                let w = witness(id);
                let name = &self.vars[id].ident;
                out.extend(quote!(#w.bind(&#name);));
            }
        }
        out
    }

    /// Variables in `scope` that are used by code in `live`.
    fn capture(&mut self, scope: &Scope, live: &BTreeSet<String>) -> Vec<usize> {
        let mut ids: Vec<usize> = live.iter().filter_map(|n| scope.lookup(&self.vars, n)).collect();
        ids.sort_unstable();
        ids.dedup();
        self.captured.extend(ids.iter().copied());
        ids
    }

    fn alloc_segment(&mut self) -> u16 {
        self.segments.push(None);
        self.edges.push(Default::default());
        self.step_hints.push(Vec::new());
        self.step_overrides.push(Vec::new());
        self.operands.push(None);
        self.detaches.push(Vec::new());
        u16::try_from(self.segments.len() - 1).expect("near-flow: too many steps")
    }

    fn in_segment<R>(&mut self, n: u16, f: impl FnOnce(&mut Self) -> R) -> R {
        let prev = self.current;
        self.current = n;
        self.rw.segment.set(n);
        let out = f(self);
        self.current = prev;
        self.rw.segment.set(prev);
        out
    }

    fn restore(&self, inputs: &[usize]) -> TokenStream {
        let mut out = TokenStream::new();
        for &id in inputs {
            let v = &self.vars[id];
            let w = witness(id);
            let name = &v.ident;
            let mutability = v.mutable.then(|| quote!(mut));
            out.extend(quote! {
                #[allow(unused_mut)]
                let #mutability #name = #w.restore(__flow_vars.next());
            });
        }
        out
    }

    fn stash(&self, inputs: &[usize]) -> TokenStream {
        let names = inputs.iter().map(|&id| &self.vars[id].ident);
        quote!(::std::vec![#(::near_flow::__private::stash(#names)),*])
    }

    fn error(&mut self, span: Span, msg: &str) -> TokenStream {
        self.errors.push(syn::Error::new(span, msg));
        TokenStream::new()
    }

    // -----------------------------------------------------------------------

    fn lower_block(
        &mut self,
        stmts: Vec<Stmt>,
        scope: &mut Scope,
        k: &Cont,
        live_out: &BTreeSet<String>,
    ) -> TokenStream {
        let mut out = TokenStream::new();
        let diverges = stmts.last().is_some_and(diverges);
        let mut stmts: std::collections::VecDeque<Stmt> = stmts.into();
        while let Some(stmt) = stmts.pop_front() {
            if stmts.is_empty() {
                if let Stmt::Expr(e, None) = stmt {
                    out.extend(self.lower_tail(e, scope, k, live_out));
                    return out;
                }
            }
            if !contains_await(&stmt) {
                out.extend(self.plain_stmt(stmt, scope));
                continue;
            }
            let mut stmt = stmt;
            let ph = placeholder(self.awaits);
            let mut blocked = None;
            let hoisted = hoist_stmt(&mut stmt, &ph, &mut blocked);
            if let Some(e) = blocked {
                self.errors.push(e);
                return out;
            }
            if let Some(operand) = hoisted {
                let mut remaining = vec![stmt];
                remaining.extend(stmts);
                out.extend(self.await_boundary(operand, remaining, scope, k, live_out));
                return out;
            }
            let span = stmt.span();
            match split_form(stmt) {
                Some((bind, expr)) => {
                    let rest: Vec<Stmt> = stmts.into();
                    out.extend(self.split_stmt(bind, expr, rest, scope, k, live_out));
                }
                None => {
                    out.extend(self.error(span, UNSUPPORTED));
                }
            }
            return out;
        }
        // A block that ends in `return ..;` (or a panic) has no value: passing
        // `()` on to the continuation would not type-check.
        if !diverges {
            out.extend(self.apply(None, scope, k));
        }
        out
    }

    fn plain_stmt(&mut self, stmt: Stmt, scope: &mut Scope) -> TokenStream {
        let cur = self.current as usize;
        match crate::hints::statement_gas(&stmt) {
            Some(Ok(StepSetting::Hint(e))) => self.step_hints[cur].push(e),
            Some(Ok(StepSetting::Exact(e))) => self.step_overrides[cur].push(e),
            Some(Err(e)) => self.errors.push(e),
            None => {}
        }
        let detached = crate::hints::detached_calls(|f| syn::visit::Visit::visit_stmt(f, &stmt));
        self.detaches[cur].extend(detached);
        let stmt = self.rw.rewrite_stmt(stmt);
        let mut out = stmt.to_token_stream();
        if let Stmt::Local(local) = &stmt {
            let bs = pattern_bindings(&local.pat);
            let ids = self.declare_all(&bs, scope);
            out.extend(self.binds(&ids));
        }
        out
    }

    fn lower_tail(
        &mut self,
        e: Expr,
        scope: &mut Scope,
        k: &Cont,
        live_out: &BTreeSet<String>,
    ) -> TokenStream {
        if !contains_await(&e) {
            return self.apply(Some(e), scope, k);
        }
        let mut stmt = Stmt::Expr(e, None);
        let ph = placeholder(self.awaits);
        let mut blocked = None;
        let hoisted = hoist_stmt(&mut stmt, &ph, &mut blocked);
        if let Some(e) = blocked {
            self.errors.push(e);
            return TokenStream::new();
        }
        if let Some(operand) = hoisted {
            return self.await_boundary(operand, vec![stmt], scope, k, live_out);
        }
        let Stmt::Expr(e, None) = stmt else { unreachable!() };
        if is_split_expr(&e) {
            // Branches deliver their values straight to `k`: no join needed.
            return self.branches(e, scope, k, live_out);
        }
        let span = e.span();
        self.error(span, UNSUPPORTED)
    }

    /// Applies continuation `k` to `value` (the block's tail, or `()`).
    fn apply(&mut self, value: Option<Expr>, scope: &Scope, k: &Cont) -> TokenStream {
        if let Some(v) = &value {
            let detached = crate::hints::detached_calls(|f| syn::visit::Visit::visit_expr(f, v));
            self.detaches[self.current as usize].extend(detached);
        }
        match k {
            Cont::Tail => match value {
                Some(v) => self.rw.tail_return(v),
                None => {
                    let exit = self.rw.exit_index("end", Span::call_site());
                    quote!(return ::near_flow::__private::returning((), #exit))
                }
            },
            Cont::Join { label, bind, inputs } => {
                let value = match value {
                    Some(v) => self.rw.rewrite_expr(v).to_token_stream(),
                    None => quote!(()),
                };
                let mut out = TokenStream::new();
                let mut pattern_ids: Vec<usize> = Vec::new();
                match bind {
                    Some((pat, ids)) => {
                        out.extend(quote!(let #pat = #value;));
                        out.extend(self.binds(ids));
                        pattern_ids.extend(ids);
                    }
                    None => out.extend(quote!(let _ = #value;)),
                }
                for &id in inputs {
                    if pattern_ids.contains(&id) {
                        continue;
                    }
                    let name = self.vars[id].ident.clone();
                    if scope.lookup(&self.vars, &name.to_string()) != Some(id) {
                        self.errors.push(syn::Error::new(
                            name.span(),
                            format!(
                                "near-flow: `{name}` is shadowed inside a branch that awaits, but the \
                                 outer `{name}` is used after the branch; rename the inner binding"
                            ),
                        ));
                    }
                }
                self.edges[self.current as usize].1.push(*label);
                let stash = self.stash(inputs);
                let label = join_const(*label);
                out.extend(quote! {
                    __flow_cont = ::near_flow::__private::Continuation {
                        flow: 0,
                        step: #label,
                        schema: [0u8; 8],
                        vars: #stash,
                        ..::core::default::Default::default()
                    };
                    continue '__flow_loop;
                });
                out
            }
        }
    }

    fn await_boundary(
        &mut self,
        operand: Expr,
        remaining: Vec<Stmt>,
        scope: &mut Scope,
        k: &Cont,
        live_out: &BTreeSet<String>,
    ) -> TokenStream {
        let aw = self.awaits;
        self.awaits += 1;
        let mut live = uses_in_stmts(&remaining);
        live.extend(live_out.iter().cloned());
        let captured = self.capture(scope, &live);
        let next = self.alloc_segment();
        self.edges[self.current as usize].0.push(next);
        self.operands[next as usize] = Some(operand.clone());

        let operand_span = operand.span();
        let await_location = crate::analysis::location(operand_span);
        let operand = self.rw.rewrite_expr(operand);
        let w = await_witness(aw);
        let stash = self.stash(&captured);
        let meta = self.meta;
        let cap = self.cap;
        let captured_witnesses = captured.iter().map(|&id| witness(id));
        let types = quote!(&[#(#captured_witnesses.type_name(),)* #w.type_name()]);
        let pre = quote_spanned! {operand_span=>
            let __flow_call = ::near_flow::__private::into_awaitable(#operand);
            #w.bind(&__flow_call);
            let (__flow_calls, __flow_meta) = ::near_flow::__private::await_calls(__flow_call, #cap);
            return ::near_flow::__private::Exit::Await {
                calls: __flow_calls,
                next: #meta.continuation(#next, #stash, __flow_meta, #types),
            };
        };

        let mut body = quote!(::near_flow::__private::check_layout(&#meta, #next, &__flow_schema, #types););
        body.extend(self.restore(&captured));
        let ph = placeholder(aw);
        body.extend(quote! {
            let #ph = ::near_flow::__private::resume_awaitable(&#w, &mut __flow_results);
        });
        let mut next_scope = Scope { vars: captured.clone() };
        // The awaited value is an ordinary local from here on: a later
        // `.await` in the same statement may need to carry it.
        let ph_id = self.declare(&Binding { ident: ph, mutable: false, ty: None }, &mut next_scope);
        body.extend(self.binds(&[ph_id]));
        body.extend(self.in_segment(next, |l| l.lower_block(remaining, &mut next_scope, k, live_out)));
        self.segments[next as usize] = Some(Segment {
            kind: SegmentKind::AfterAwait,
            inputs: captured,
            body,
            location: Some(await_location),
        });
        pre
    }

    fn split_stmt(
        &mut self,
        bind: Option<Pat>,
        expr: Expr,
        rest: Vec<Stmt>,
        scope: &mut Scope,
        k: &Cont,
        live_out: &BTreeSet<String>,
    ) -> TokenStream {
        let mut rest_live = uses_in_stmts(&rest);
        rest_live.extend(live_out.iter().cloned());

        let mut join_scope = scope.clone();
        let bind = bind.map(|pat| {
            let bs = pattern_bindings(&pat);
            let ids = self.declare_all(&bs, &mut join_scope);
            (pat, ids)
        });
        let inputs = self.capture(&join_scope, &rest_live);
        let label = self.join_labels.len();
        self.join_labels.push(None);
        let kj = Cont::Join { label, bind, inputs: inputs.clone() };

        let code = self.branches(expr, scope, &kj, &rest_live);

        let n = self.alloc_segment();
        self.join_labels[label] = Some(n);
        let mut body = self.restore(&inputs);
        let mut next_scope = Scope { vars: inputs.clone() };
        body.extend(self.in_segment(n, |l| l.lower_block(rest, &mut next_scope, k, live_out)));
        self.segments[n as usize] = Some(Segment { kind: SegmentKind::Join, inputs, body, location: None });
        code
    }

    /// Lowers each branch of an `if` / `match` / block with continuation `k`.
    fn branches(&mut self, expr: Expr, scope: &Scope, k: &Cont, live_out: &BTreeSet<String>) -> TokenStream {
        match expr {
            Expr::If(i) => {
                let then_bindings = cond_bindings(&i.cond);
                let cond = self.rw.rewrite_expr(*i.cond);
                let mut then_scope = scope.clone();
                let ids = self.declare_all(&then_bindings, &mut then_scope);
                let mut then_code = self.binds(&ids);
                then_code.extend(self.lower_block(i.then_branch.stmts, &mut then_scope, k, live_out));
                let else_stmts = match i.else_branch {
                    None => Vec::new(),
                    Some((_, e)) => expr_to_stmts(*e),
                };
                let mut else_scope = scope.clone();
                let else_code = self.lower_block(else_stmts, &mut else_scope, k, live_out);
                quote!(if #cond { #then_code } else { #else_code })
            }
            Expr::Match(m) => {
                let scrutinee = self.rw.rewrite_expr(*m.expr);
                let mut arms = TokenStream::new();
                for arm in m.arms {
                    let mut arm_scope = scope.clone();
                    let bs = pattern_bindings(&arm.pat);
                    let ids = self.declare_all(&bs, &mut arm_scope);
                    let mut code = self.binds(&ids);
                    code.extend(self.lower_block(expr_to_stmts(*arm.body), &mut arm_scope, k, live_out));
                    let attrs = &arm.attrs;
                    let pat = &arm.pat;
                    let guard = arm.guard.map(|(if_token, g)| {
                        let g = self.rw.rewrite_expr(*g);
                        quote!(#if_token #g)
                    });
                    arms.extend(quote!(#(#attrs)* #pat #guard => { #code }));
                }
                quote!(match #scrutinee { #arms })
            }
            Expr::Block(b) => {
                let mut s = scope.clone();
                let code = self.lower_block(b.block.stmts, &mut s, k, live_out);
                quote!({ #code })
            }
            other => {
                let span = other.span();
                self.error(span, UNSUPPORTED)
            }
        }
    }
}

const UNSUPPORTED: &str = "near-flow: this `.await` is not in a supported position. v0.1 supports \
     `.await` in statements, `let` and `let ... else` initializers, `match` scrutinees, the tail \
     expression, and inside the branches of a statement-level `if`/`match`/block (including \
     `let x = if .. { .. }`)";

/// Whether a statement obviously diverges (`return`, `break`, `continue`,
/// `panic!`-like macros, `env::panic_str`).
fn diverges(stmt: &Stmt) -> bool {
    fn macro_diverges(m: &syn::Macro) -> bool {
        m.path.segments.last().is_some_and(|s| {
            matches!(s.ident.to_string().as_str(), "panic" | "unreachable" | "todo" | "unimplemented")
        })
    }
    match stmt {
        Stmt::Expr(e, Some(_)) => match e {
            Expr::Return(_) | Expr::Break(_) | Expr::Continue(_) => true,
            Expr::Macro(m) => macro_diverges(&m.mac),
            Expr::Call(c) => matches!(&*c.func, Expr::Path(p)
                if p.path.segments.last().is_some_and(|s| s.ident == "panic_str" || s.ident == "abort")),
            _ => false,
        },
        Stmt::Macro(m) => macro_diverges(&m.mac),
        _ => false,
    }
}

fn is_split_expr(e: &Expr) -> bool {
    match e {
        Expr::If(_) | Expr::Match(_) => true,
        Expr::Block(b) => b.label.is_none() && b.attrs.is_empty(),
        _ => false,
    }
}

/// `if`/`match`/block statements whose branches await: `(binding, expr)`.
fn split_form(stmt: Stmt) -> Option<(Option<Pat>, Expr)> {
    match stmt {
        Stmt::Expr(e, _) if is_split_expr(&e) => Some((None, e)),
        Stmt::Local(local) => {
            let init = local.init?;
            if init.diverge.is_some() || !is_split_expr(&init.expr) {
                return None;
            }
            Some((Some(local.pat), *init.expr))
        }
        _ => None,
    }
}

fn expr_to_stmts(e: Expr) -> Vec<Stmt> {
    match e {
        Expr::Block(b) if b.label.is_none() && b.attrs.is_empty() => b.block.stmts,
        other => vec![Stmt::Expr(other, None)],
    }
}

fn layouts(l: &Lowerer<'_>, segments: &[Segment]) -> Vec<String> {
    segments
        .iter()
        .enumerate()
        .map(|(n, s)| {
            let kind = match s.kind {
                SegmentKind::Entry => "entry",
                SegmentKind::AfterAwait => "await",
                SegmentKind::Join => "join",
            };
            let vars: Vec<String> = s
                .inputs
                .iter()
                .map(|&id| {
                    let v = &l.vars[id];
                    let ty = v.ty.as_ref().map(|t| t.to_token_stream().to_string()).unwrap_or_default();
                    format!("{}{}:{}", if v.mutable { "mut " } else { "" }, v.ident, ty)
                })
                .collect();
            format!("{n}/{kind}/{}", vars.join(","))
        })
        .collect()
}

fn run_pass<'a>(
    params: &[Param],
    body: &syn::Block,
    rw: &'a Rewriter,
    meta: &'a TokenStream,
    cap: &'a TokenStream,
    known: Option<HashSet<usize>>,
) -> (Lowerer<'a>, Vec<Segment>) {
    let mut l = Lowerer {
        vars: Vec::new(),
        captured: HashSet::new(),
        known_captured: known,
        segments: Vec::new(),
        join_labels: Vec::new(),
        edges: Vec::new(),
        step_hints: Vec::new(),
        step_overrides: Vec::new(),
        operands: Vec::new(),
        detaches: Vec::new(),
        current: 0,
        awaits: 0,
        errors: Vec::new(),
        rw,
        meta,
        cap,
    };
    let entry = l.alloc_segment();
    rw.segment.set(entry);
    let mut scope = Scope::default();
    let bindings: Vec<Binding> = params
        .iter()
        .map(|p| Binding { ident: p.ident.clone(), mutable: p.mutable, ty: Some(p.ty.clone()) })
        .collect();
    let ids = l.declare_all(&bindings, &mut scope);
    let names = params.iter().map(|p| {
        let m = p.mutable.then(|| quote!(mut));
        let i = &p.ident;
        quote!(#m #i)
    });
    let mut code = quote! {
        let (#(#names,)*) = __flow_params
            .take()
            .unwrap_or_else(|| ::near_flow::__private::near_sdk::env::panic_str("near-flow: missing parameters"));
    };
    code.extend(l.binds(&ids));
    code.extend(l.lower_block(body.stmts.clone(), &mut scope, &Cont::Tail, &BTreeSet::new()));
    l.segments[entry as usize] =
        Some(Segment { kind: SegmentKind::Entry, inputs: Vec::new(), body: code, location: None });
    let segments = std::mem::take(&mut l.segments).into_iter().map(|s| s.expect("segment")).collect();
    (l, segments)
}

pub fn lower(
    params: &[Param],
    body: &syn::Block,
    rw: &Rewriter,
    meta: &TokenStream,
    cap: &TokenStream,
) -> syn::Result<Lowered> {
    // Pass 1 finds which locals are captured; pass 2 emits witness bindings
    // for exactly those (binding every local would tie unrelated borrows to
    // the witnesses' lifetimes).
    let (pass1, _) = run_pass(params, body, rw, meta, cap, None);
    crate::analysis::combine(pass1.errors)?;
    rw.forwards.borrow_mut().clear();
    let (l, segments) = run_pass(params, body, rw, meta, cap, Some(pass1.captured));
    crate::analysis::combine(l.errors.clone())?;

    let mut witnesses: Vec<Ident> =
        l.known_captured.as_ref().unwrap().iter().map(|&id| witness(id)).collect();
    witnesses.sort();
    witnesses.extend((0..l.awaits).map(await_witness));

    let join_consts = l
        .join_labels
        .iter()
        .enumerate()
        .map(|(label, n)| {
            let c = join_const(label);
            let n = n.expect("join label");
            quote!(const #c: u16 = #n;)
        })
        .collect();

    let layouts = layouts(&l, &segments);
    let forwards = rw.forwards.borrow();
    let edges = l
        .edges
        .iter()
        .enumerate()
        .map(|(n, (awaits, labels))| {
            let operand = l.operands[n].as_ref();
            Edges {
                awaits: awaits.clone(),
                joins: labels.iter().map(|&label| l.join_labels[label].expect("join label")).collect(),
                forwards: forwards.get(&(n as u16)).cloned().unwrap_or_default(),
                hints: l.step_hints[n].clone(),
                overrides: l.step_overrides[n].clone(),
                calls: operand
                    .map(|o| crate::hints::awaited_calls(o).iter().map(crate::hints::call_gas).collect())
                    .unwrap_or_default(),
                detached: l.detaches[n].clone(),
                code: format!(
                    "{} / {}",
                    segments[n].body,
                    operand.map(|o| o.to_token_stream().to_string()).unwrap_or_default()
                ),
            }
        })
        .collect();
    Ok(Lowered { segments, edges, witnesses, join_consts, layouts })
}
