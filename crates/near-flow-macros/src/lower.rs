//! Lowering a flow body into steps.
//!
//! The body is split at every `.await` into *segments*. A segment is a match
//! arm of one generated step function; it starts by restoring its carried
//! locals and ends with a terminator:
//!
//! * `.await`: evaluate the awaited operand, stash the locals that live across
//!   it and exit with `Exit::Await` (a receipt boundary);
//! * a jump to a *join* segment where branches that awaited rejoin (in the
//!   same receipt, so code after an `if`/`match` is never duplicated);
//! * `Exit::Return` / `Exit::Forward` for the flow's result.
//!
//! All segments live in one function body, so a carried local's type,
//! inferred where it is bound, flows to the segments that restore it through
//! a per-local `Witness`. Segments are numbered so that every binding site
//! precedes, in source order, every segment that restores it.

use std::collections::{BTreeSet, HashSet};

use proc_macro2::{Ident, Span, TokenStream};
use quote::{format_ident, quote, quote_spanned, ToTokens};
use syn::spanned::Spanned;
use syn::{Expr, Pat, Stmt};

use crate::analysis::{
    cond_bindings, contains_await, hoist_stmt, live_before, pattern_bindings, Binding, LoopTarget, Rewriter,
};
use crate::call_sites::CallSite;
use crate::gas::Count;

pub struct Param {
    pub ident: Ident,
    pub mutable: bool,
    pub ty: syn::Type,
}

/// Per-contract settings the lowering needs.
pub struct Options<'a> {
    pub meta: &'a TokenStream,
    /// Prefix of the flow's generated gas constants.
    pub prefix: &'a str,
    /// `trace_labels` and `trace_notes`, for the continuation's bound.
    pub trace_labels: u8,
    pub trace_notes: u8,
    pub max_continuation_len: usize,
    /// Locals and parameters marked `#[flow(unbounded)]`.
    pub unbounded: &'a HashSet<String>,
}

#[derive(Clone)]
struct Var {
    ident: Ident,
    mutable: bool,
    /// Initialized with a `join!` or `join_all`, which must be awaited
    /// where it's built.
    join: bool,
    /// Marked `#[flow(unbounded)]`: carried without a size bound.
    unbounded: bool,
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

pub struct Segment {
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
    pub forwards: Vec<CallSite>,
    /// The calls awaited to resume into this segment.
    pub calls: Vec<CallSite>,
    /// When this segment resumes from `join_all::<N, _>(..)`: `N`, and
    /// the call it joins.
    pub join_all: Option<Count>,
    pub join_call: CallSite,
    /// The segment panics before it can do anything else, so its receipt
    /// reverts whatever it spent.
    pub panics: bool,
    /// The size of the continuation it resumes with, as the step function
    /// computes it.
    pub continuation: Option<TokenStream>,
    /// Whether its code uses `self`, and so the contract's state.
    pub uses_self: bool,
    /// The segment's `.detach()` calls.
    pub detached: Vec<CallSite>,
    /// The segment's code and the `.await` it resumes from, for its layout
    /// hash.
    pub code: String,
}

/// A loop containing `.await`, split into segments.
pub struct LoopInfo {
    /// The segment that checks the bound and starts each iteration.
    pub head: u16,
    /// The segment after the loop.
    pub exit: u16,
    pub count: Count,
    /// The head and every segment of the body.
    pub body: Vec<u16>,
}

struct LoopBuild {
    head: u16,
    exit: u16,
    count: Count,
    body_end: u16,
}

struct Bound {
    count: Expr,
}

#[allow(clippy::large_enum_variant)]
enum LoopKind {
    For(Pat, Expr),
    While(Expr),
    Loop,
}

pub struct Lowered {
    pub loops: Vec<LoopInfo>,
    pub segments: Vec<Segment>,
    /// Per segment.
    pub edges: Vec<Edges>,
    /// Witness idents for carried locals and for awaited operands.
    pub witnesses: Vec<Ident>,
    /// Per `.await`: a witness of the types it carries.
    pub carried: Vec<Ident>,
    /// `const` declarations for join labels.
    pub join_consts: TokenStream,
    /// The `.await`s (by the segment each resumes into) outside every loop:
    /// in the entry's receipt, those charge their calls' arguments as sent.
    pub outside_loops: BTreeSet<u16>,
    /// What each bounded loop is, with its location, for the trace line
    /// when it reaches its bound. Kept out of the steps' code, so that moving
    /// a flow in its file doesn't change its lockfile keys.
    pub bounds: Vec<String>,
}

struct Lowerer<'a> {
    vars: Vec<Var>,
    carried_vars: HashSet<usize>,
    known_carried: Option<HashSet<usize>>,
    segments: Vec<Option<Segment>>,
    join_labels: Vec<Option<u16>>,
    /// Per segment: awaited successors and join labels jumped to.
    edges: Vec<(Vec<u16>, Vec<usize>)>,
    operands: Vec<Option<Expr>>,
    continuations: Vec<Option<TokenStream>>,
    outside_loops: BTreeSet<u16>,
    /// Witnesses of what each `.await` with only bounded locals carries.
    carried: Vec<Ident>,
    detaches: Vec<Vec<CallSite>>,
    /// Per segment: whether it panics before it can do anything else.
    panics: Vec<bool>,
    /// See [`Lowered::bounds`].
    bounds: Vec<String>,
    loops: Vec<LoopBuild>,
    /// The loops enclosing the code being lowered, innermost last.
    loop_stack: Vec<usize>,
    current: u16,
    awaits: usize,
    errors: Vec<syn::Error>,
    rw: &'a Rewriter,
    opts: &'a Options<'a>,
}

fn witness(id: usize) -> Ident {
    format_ident!("__flow_w{}", id)
}
fn await_witness(id: usize) -> Ident {
    format_ident!("__flow_aw{}", id)
}
fn carried_witness(id: usize) -> Ident {
    format_ident!("__flow_cw{}", id)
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
    /// Records a bounded loop's label, returning its index in
    /// [`Lowered::bounds`].
    fn bound(&mut self, label: String) -> usize {
        self.bounds.push(label);
        self.bounds.len() - 1
    }

    fn declare(&mut self, b: &Binding, scope: &mut Scope) -> usize {
        let id = self.vars.len();
        let unbounded = self.opts.unbounded.contains(&b.ident.to_string());
        self.vars.push(Var { ident: b.ident.clone(), mutable: b.mutable, join: false, unbounded });
        scope.vars.push(id);
        id
    }

    fn declare_all(&mut self, bs: &[Binding], scope: &mut Scope) -> Vec<usize> {
        bs.iter().map(|b| self.declare(b, scope)).collect()
    }

    /// `__flow_wN.bind(&x);` for the given vars that are carried somewhere.
    fn binds(&self, ids: &[usize]) -> TokenStream {
        let Some(known) = &self.known_carried else { return TokenStream::new() };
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
    fn carry(&mut self, scope: &Scope, live: &BTreeSet<String>) -> Vec<usize> {
        let mut ids: Vec<usize> = live.iter().filter_map(|n| scope.lookup(&self.vars, n)).collect();
        ids.sort_unstable();
        ids.dedup();
        self.carried_vars.extend(ids.iter().copied());
        ids
    }

    fn alloc_segment(&mut self) -> u16 {
        self.segments.push(None);
        self.edges.push(Default::default());
        self.operands.push(None);
        self.detaches.push(Vec::new());
        self.panics.push(false);
        self.continuations.push(None);
        u16::try_from(self.segments.len() - 1).expect("near-flow: too many steps")
    }

    /// Lowers `stmts` as segment `n`'s own code.
    fn lower_segment(
        &mut self,
        n: u16,
        stmts: Vec<Stmt>,
        scope: &mut Scope,
        k: &Cont,
        live_out: &BTreeSet<String>,
    ) -> TokenStream {
        self.panics[n as usize] = panics_first(&stmts);
        self.in_segment(n, |l| l.lower_block(stmts, scope, k, live_out))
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

    /// [`Self::stash`] across an `.await`: each local needs a size bound
    /// (spanned at the local) unless it is marked `#[flow(unbounded)]`.
    fn stash_carried(&self, inputs: &[usize]) -> TokenStream {
        let stashes = inputs.iter().map(|&id| {
            let v = &self.vars[id];
            let name = &v.ident;
            if v.unbounded {
                quote!(::near_flow::__private::stash(#name))
            } else {
                quote_spanned!(name.span()=> ::near_flow::__private::stash_carried(#name))
            }
        });
        quote!(::std::vec![#(#stashes),*])
    }

    /// The compile-time check that what an `.await` carries fits the
    /// continuation's cap, binding its types for the gas plan; and the
    /// continuation's size, which the plan charges. Its carried witness gets
    /// the bounded locals, whose layout the continuation's schema checks; a
    /// `#[flow(unbounded)]` local has none, so with one there is no check
    /// and the size is the cap.
    fn fits(&mut self, inputs: &[usize], at: Span, aw: usize) -> (TokenStream, TokenStream) {
        let bounded: Vec<usize> = inputs.iter().copied().filter(|&id| !self.vars[id].unbounded).collect();
        let list = bounded.iter().rev().fold(quote!(()), |rest, &id| {
            let name = &self.vars[id].ident;
            quote!((&#name, #rest))
        });
        let (labels, notes, cap) =
            (self.opts.trace_labels as usize, self.opts.trace_notes as usize, self.opts.max_continuation_len);
        let (w, c) = (await_witness(aw), carried_witness(aw));
        self.carried.push(c.clone());
        let bind = quote_spanned!(at=> #c.bind(&#list););
        if bounded.len() < inputs.len() {
            return (bind, quote!(::near_flow::__private::bound::unbounded_continuation(#cap)));
        }
        (
            quote_spanned! {at=>
                ::near_flow::__private::bound::fits::<_, _, #labels, #notes, #cap>(&__flow_call, &#list);
                #bind
            },
            quote!(::near_flow::__private::bound::continuation::<_, _, #labels, #notes>(&#w, &#c)),
        )
    }

    /// Stashes `inputs` (after binding `value` to `bind`) and jumps to join
    /// `label`.
    fn jump(
        &self,
        label: usize,
        bind: Option<&(Pat, Vec<usize>)>,
        inputs: &[usize],
        value: TokenStream,
    ) -> TokenStream {
        let mut out = match bind {
            Some((pat, ids)) => {
                let binds = self.binds(ids);
                quote!(let #pat = #value; #binds)
            }
            None => quote!(let _ = #value;),
        };
        let stash = self.stash(inputs);
        let label = join_const(label);
        out.extend(quote! {
            __flow_cont = ::near_flow::__private::Continuation {
                step: #label,
                vars: #stash,
                ..::core::default::Default::default()
            };
            continue '__flow_loop;
        });
        out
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
            if is_loop_stmt(&stmt) {
                if contains_await(&stmt) {
                    let tail = stmts.is_empty() && matches!(&stmt, Stmt::Expr(_, None));
                    out.extend(self.loop_stmt(stmt, tail, stmts.into(), scope, k, live_out));
                    return out;
                }
                if let Some(attr) = loop_attrs(&stmt).iter().find(|a| a.path().is_ident("max_iterations")) {
                    let span = attr.span();
                    self.error(span, "near-flow: `max_iterations` only applies to loops containing `.await`");
                }
            }
            let tail = stmts.is_empty() && matches!(&stmt, Stmt::Expr(_, None));
            if !contains_await(&stmt) {
                if tail {
                    let Stmt::Expr(e, None) = stmt else { unreachable!() };
                    out.extend(self.apply(Some(e), scope, k));
                    return out;
                }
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
                // Branches deliver the flow's value straight to `k`: no join.
                Some((None, expr)) if tail => out.extend(self.branches(expr, scope, k, live_out)),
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
        let detached = crate::call_sites::detached_calls(|f| syn::visit::Visit::visit_stmt(f, &stmt));
        self.detaches[cur].extend(detached);
        let stmt = self.rw.rewrite_stmt(stmt);
        let mut out = stmt.to_token_stream();
        if let Stmt::Local(local) = &stmt {
            let bs = pattern_bindings(&local.pat);
            let ids = self.declare_all(&bs, scope);
            if let (Pat::Ident(_), Some(init)) = (&local.pat, &local.init) {
                if is_join(&init.expr) {
                    ids.iter().for_each(|&id| self.vars[id].join = true);
                }
            }
            out.extend(self.binds(&ids));
        }
        out
    }

    /// Applies continuation `k` to `value` (the block's tail, or `()`).
    fn apply(&mut self, value: Option<Expr>, scope: &Scope, k: &Cont) -> TokenStream {
        if let Some(v) = &value {
            let detached = crate::call_sites::detached_calls(|f| syn::visit::Visit::visit_expr(f, v));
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
                let bound: &[usize] = bind.as_ref().map_or(&[], |(_, ids)| ids);
                for &id in inputs.iter().filter(|id| !bound.contains(id)) {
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
                self.jump(*label, bind.as_ref(), inputs, value)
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
        let carried = self.carry(scope, &live_before(&remaining, live_out));
        let next = self.alloc_segment();
        self.edges[self.current as usize].0.push(next);
        self.operands[next as usize] = Some(operand.clone());

        let operand_span = operand.span();
        let await_location = crate::analysis::location(operand_span);
        if let Expr::Path(p) = &operand {
            let stored = p.path.get_ident().and_then(|i| scope.lookup(&self.vars, &i.to_string()));
            if stored.is_some_and(|id| self.vars[id].join) {
                self.errors.push(syn::Error::new_spanned(
                    &operand,
                    "near-flow: await a `join!` or `join_all` where it's built, \
                     `join_all::<N, _>(calls).await`, so the gas plan sees its calls",
                ));
            }
        }
        // A `join_all` sends what its `BoundedVec` holds, at most `N`: the plan
        // covers all of them, so there's nothing to check.
        let calls_check = match crate::call_sites::join_all_bound(&operand) {
            Some(Err(e)) => {
                self.errors.push(e);
                TokenStream::new()
            }
            Some(Ok(bound)) => {
                match Count::new(&bound) {
                    Count::Lit(0) => self.errors.push(syn::Error::new_spanned(&bound, ZERO_JOIN_BOUND)),
                    Count::Lit(n) if n > 128 => self.errors.push(syn::Error::new_spanned(
                        &bound,
                        "near-flow: `join_all` can wait for at most 128 receipts (the most a callback can wait for)",
                    )),
                    _ => {}
                }
                TokenStream::new()
            }
            None => {
                let planned = crate::call_sites::awaited_calls(&operand).len();
                quote!(::near_flow::__private::check_calls::<#planned, _>(&__flow_call);)
            }
        };
        let operand = self.rw.rewrite_expr(operand);
        let names = crate::gas::Names { prefix: self.opts.prefix };
        let step_cost = names.receipt_at(next);
        let loop_terms = self.loop_stack.iter().map(|&l| {
            let cost = names.iteration_at(l);
            let iter = iter_var(l);
            let count = self.loops[l].count.tokens();
            quote!(+ __flow_costs[Self::#cost] * (#count - #iter))
        });
        let reserve = quote!(__flow_costs[Self::#step_cost] #(#loop_terms)*);
        let has_depth = names.has_depth();
        let (sizes_at, sizes_end) = (names.sizes_at(next), names.sizes_end(next));
        // Inside a loop, a later iteration of this `.await` may send more.
        let actual = self.loop_stack.is_empty();
        if actual {
            self.outside_loops.insert(next);
        }
        let w = await_witness(aw);
        let stash = self.stash_carried(&carried);
        let (fits, continuation) = self.fits(&carried, operand_span, aw);
        // The layout of what this `.await` carries with a bound, mixed into
        // the continuation's schema.
        let c = carried_witness(aw);
        let layout = quote!(#c.layout());
        self.continuations[next as usize] = Some(continuation);
        let meta = self.opts.meta;
        let pre = quote_spanned! {operand_span=>
            let __flow_call = ::near_flow::__private::into_awaitable(#operand);
            #calls_check
            #fits
            #w.bind(&__flow_call);
            let __flow_pending = ::near_flow::__private::pending_calls(__flow_call);
            let (__flow_sizes, __flow_costs) =
                __flow_plan_await(Self::#sizes_at..Self::#sizes_end, #actual, &__flow_pending);
            let __flow_planned = &__flow_sizes[Self::#sizes_at..Self::#sizes_end];
            let (__flow_calls, __flow_meta) = ::near_flow::__private::await_calls(__flow_pending, __flow_planned, &#meta);
            // The resume receipt's reservation; and, toward calls that
            // reserve a depth, what the receipts after it reserve for them
            // (ADR 0010).
            let __flow_reserve = |__flow_costs: &[u64]| -> u64 { #reserve };
            let __flow_passing = if Self::#has_depth {
                let (minimum, full) = __flow_full(&__flow_sizes);
                ::near_flow::__private::Passing {
                    minimum,
                    ahead: __flow_reserve(&full).saturating_sub(__flow_reserve(&__flow_costs)),
                }
            } else {
                ::near_flow::__private::Passing::default()
            };
            return #meta.await_exit(
                #next, #layout, #stash, __flow_meta, __flow_reserve(&__flow_costs), __flow_passing, __flow_calls,
                __flow_planned[0],
            );
        };

        let mut body = quote!(::near_flow::__private::check_layout(&#meta, #next, #layout, &__flow_schema););
        body.extend(self.restore(&carried));
        let ph = placeholder(aw);
        body.extend(quote! {
            let #ph = ::near_flow::__private::resume_awaitable(&#w, &mut __flow_results);
        });
        let mut next_scope = Scope { vars: carried.clone() };
        // The awaited value is an ordinary local from here on: a later
        // `.await` in the same statement may need to carry it.
        let ph_id = self.declare(&Binding { ident: ph, mutable: false }, &mut next_scope);
        body.extend(self.binds(&[ph_id]));
        body.extend(self.lower_segment(next, remaining, &mut next_scope, k, live_out));
        self.segments[next as usize] = Some(Segment { body, location: Some(await_location) });
        pre
    }

    /// A loop containing `.await`: the code before it jumps to a head segment
    /// that checks the bound and starts each iteration; the body jumps back
    /// to the head; the head (or `break`) jumps to an exit segment.
    fn loop_stmt(
        &mut self,
        stmt: Stmt,
        tail: bool,
        rest: Vec<Stmt>,
        scope: &mut Scope,
        k: &Cont,
        live_out: &BTreeSet<String>,
    ) -> TokenStream {
        let (bind, mut attrs, expr) = match stmt {
            Stmt::Local(l) => (Some(l.pat), l.attrs, *l.init.expect("loop initializer").expr),
            Stmt::Expr(e, _) => (None, Vec::new(), e),
            _ => unreachable!(),
        };
        let span = expr.span();
        let (label, body, kind) = match expr {
            Expr::ForLoop(f) => {
                attrs.extend(f.attrs);
                (f.label, f.body, LoopKind::For(*f.pat, *f.expr))
            }
            Expr::While(w) => {
                attrs.extend(w.attrs);
                (w.label, w.body, LoopKind::While(*w.cond))
            }
            Expr::Loop(l) => {
                attrs.extend(l.attrs);
                (l.label, l.body, LoopKind::Loop)
            }
            _ => unreachable!(),
        };
        let bound = match take_bound(&mut attrs, span) {
            Ok(b) => b,
            Err(e) => {
                self.errors.push(e);
                return TokenStream::new();
            }
        };
        let value_span = break_value(&body, label.as_ref())
            .or_else(|| (bind.is_some() || (tail && matches!(kind, LoopKind::Loop))).then_some(span));
        if let Some(at) = value_span {
            return self.error(at, NO_VALUE);
        }

        let li = self.loops.len();
        let count = Count::new(&bound.count);
        let count_tokens = count.tokens();
        self.loops.push(LoopBuild { head: 0, exit: 0, count, body_end: 0 });
        // The buffer is carried across the loop's `.await`s: a missing bound
        // on its items points at the iterable.
        let items_span = match &kind {
            LoopKind::For(_, iterable) => iterable.span(),
            _ => span,
        };
        let (iter, items) = (iter_var(li), Ident::new(&format!("__flow_items_{li}"), items_span));

        let rest_live = live_before(&rest, live_out);
        let exit_inputs = self.carry(scope, &rest_live);
        let exit_label = self.join_labels.len();
        self.join_labels.push(None);

        let mut loop_scope = scope.clone();
        let mut pre = TokenStream::new();
        let mut synthetic = vec![iter.to_string()];
        if let LoopKind::For(_, iterable) = &kind {
            let iterable = self.rw.rewrite_expr(iterable.clone());
            pre.extend(quote! {
                let mut #items = ::near_flow::__private::bounded_items::<_, { #count_tokens as usize }>(#iterable);
            });
            let ids = self.declare_all(&[Binding { ident: items.clone(), mutable: true }], &mut loop_scope);
            pre.extend(self.binds(&ids));
            synthetic.push(items.to_string());
        }
        pre.extend(quote!(let mut #iter: u64 = 0;));
        let ids = self.declare_all(&[Binding { ident: iter.clone(), mutable: true }], &mut loop_scope);
        pre.extend(self.binds(&ids));

        // Live at the head: what its check and the body read before binding,
        // and, through `break` or the bound, what the code after the loop does.
        let mut head_live = live_before(&body.stmts, &rest_live);
        let (bound, cond) = match &kind {
            LoopKind::For(pat, _) => (pattern_bindings(pat), None),
            LoopKind::While(cond) => (cond_bindings(cond), Some(Stmt::Expr(cond.clone(), None))),
            LoopKind::Loop => (Vec::new(), None),
        };
        bound.iter().for_each(|b| _ = head_live.remove(&b.ident.to_string()));
        let mut head_live = live_before(cond.as_slice(), &head_live);
        head_live.extend(rest_live.iter().cloned());
        head_live.extend(synthetic);
        let head_inputs = self.carry(&loop_scope, &head_live);
        let head_label = self.join_labels.len();
        self.join_labels.push(None);
        let into_head = Cont::Join { label: head_label, bind: None, inputs: head_inputs.clone() };
        pre.extend(self.apply(None, &loop_scope, &into_head));

        let head = self.alloc_segment();
        self.join_labels[head_label] = Some(head);
        self.loops[li].head = head;
        let input_names: Vec<String> =
            head_inputs.iter().map(|&id| self.vars[id].ident.to_string()).collect();
        for name in body_bindings(&body) {
            if input_names.contains(&name) {
                self.errors.push(syn::Error::new(
                    span,
                    format!(
                        "near-flow: `{name}` is shadowed inside a loop that awaits, but the outer `{name}` \
                         is used across iterations or after the loop; rename the inner binding"
                    ),
                ));
            }
        }

        let to_exit = self.jump(exit_label, None, &exit_inputs, quote!(()));
        let continue_code = self.jump(head_label, None, &head_inputs, quote!(()));
        let break_code = self.jump(exit_label, None, &exit_inputs, quote!(()));
        self.edges[head as usize].1.push(exit_label);

        let mut body_scope = Scope { vars: head_inputs.clone() };
        let mut code = self.restore(&head_inputs);
        let meta = self.opts.meta;
        let at = self.bound(format!("loop at {}", crate::analysis::location(span)));
        let reached = quote!(::near_flow::__private::trace_bound(&#meta, #at, #count_tokens););
        // First, so that a loop at its bound never evaluates its condition.
        let check_count = quote!(if #iter >= #count_tokens { #reached #to_exit });
        match &kind {
            LoopKind::For(pat, _) => {
                code.extend(quote! {
                    let ::core::option::Option::Some(#pat) = #items.pop() else {
                        if #iter >= #count_tokens { #reached }
                        #to_exit
                    };
                });
                let ids = self.declare_all(&pattern_bindings(pat), &mut body_scope);
                code.extend(self.binds(&ids));
            }
            LoopKind::While(cond) => {
                code.extend(check_count);
                match cond {
                    Expr::Let(l) => {
                        let pat = &l.pat;
                        let value = self.rw.rewrite_expr((*l.expr).clone());
                        code.extend(quote!(let #pat = #value else { #to_exit };));
                        let ids = self.declare_all(&pattern_bindings(pat), &mut body_scope);
                        code.extend(self.binds(&ids));
                    }
                    cond => {
                        let cond = self.rw.rewrite_expr(cond.clone());
                        code.extend(quote!(if !(#cond) { #to_exit }));
                    }
                }
            }
            LoopKind::Loop => code.extend(check_count),
        }
        code.extend(quote!(#iter += 1;));

        self.rw.loops.borrow_mut().push(LoopTarget {
            label: label.map(|l| l.name.ident.to_string()),
            head_label,
            exit_label,
            continue_code,
            break_code,
        });
        self.loop_stack.push(li);
        let back = Cont::Join { label: head_label, bind: None, inputs: head_inputs };
        // The next iteration needs only what the head restores.
        let carried: BTreeSet<String> = input_names.into_iter().collect();
        // Not `lower_segment`: the head's bound and condition checks can leave
        // the loop before its body panics.
        code.extend(self.in_segment(head, |l| l.lower_block(body.stmts, &mut body_scope, &back, &carried)));
        self.loop_stack.pop();
        self.rw.loops.borrow_mut().pop();
        self.segments[head as usize] = Some(Segment { body: code, location: None });
        self.loops[li].body_end = (self.segments.len() - 1) as u16;

        let exit = self.alloc_segment();
        self.join_labels[exit_label] = Some(exit);
        self.loops[li].exit = exit;
        let mut code = self.restore(&exit_inputs);
        let mut exit_scope = Scope { vars: exit_inputs };
        code.extend(self.lower_segment(exit, rest, &mut exit_scope, k, live_out));
        self.segments[exit as usize] = Some(Segment { body: code, location: None });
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
        let rest_live = live_before(&rest, live_out);

        let mut join_scope = scope.clone();
        let bind = bind.map(|pat| {
            let bs = pattern_bindings(&pat);
            let ids = self.declare_all(&bs, &mut join_scope);
            (pat, ids)
        });
        let inputs = self.carry(&join_scope, &rest_live);
        let label = self.join_labels.len();
        self.join_labels.push(None);
        let kj = Cont::Join { label, bind, inputs: inputs.clone() };

        // The branches deliver what the pattern binds: its names, live after
        // the statement, are not live in them.
        let mut branch_live = rest_live.clone();
        if let Cont::Join { bind: Some((pat, _)), .. } = &kj {
            for b in pattern_bindings(pat) {
                branch_live.remove(&b.ident.to_string());
            }
        }
        let code = self.branches(expr, scope, &kj, &branch_live);

        let n = self.alloc_segment();
        self.join_labels[label] = Some(n);
        let mut body = self.restore(&inputs);
        let mut next_scope = Scope { vars: inputs.clone() };
        body.extend(self.lower_segment(n, rest, &mut next_scope, k, live_out));
        self.segments[n as usize] = Some(Segment { body, location: None });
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

const UNSUPPORTED: &str = "near-flow: this `.await` is not in a supported position. near-flow supports \
     `.await` in statements, `let` and `let ... else` initializers, `match` scrutinees, the tail \
     expression, and inside the branches of a statement-level `if`/`match`/block (including \
     `let x = if .. { .. }`)";

fn iter_var(l: usize) -> Ident {
    format_ident!("__flow_iter_{}", l)
}

fn loop_expr(e: &Expr) -> bool {
    matches!(e, Expr::ForLoop(_) | Expr::While(_) | Expr::Loop(_))
}

/// A loop statement, or `let pat = loop { .. };`.
fn is_loop_stmt(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Expr(e, _) => loop_expr(e),
        Stmt::Local(l) => {
            l.init.as_ref().is_some_and(|i| i.diverge.is_none() && matches!(&*i.expr, Expr::Loop(_)))
        }
        _ => false,
    }
}

fn loop_attrs(stmt: &Stmt) -> Vec<syn::Attribute> {
    let of = |e: &Expr| match e {
        Expr::ForLoop(f) => f.attrs.clone(),
        Expr::While(w) => w.attrs.clone(),
        Expr::Loop(l) => l.attrs.clone(),
        _ => Vec::new(),
    };
    match stmt {
        Stmt::Expr(e, _) => of(e),
        Stmt::Local(l) => {
            [l.attrs.clone(), l.init.as_ref().map(|i| of(&i.expr)).unwrap_or_default()].concat()
        }
        _ => Vec::new(),
    }
}

const BOUND_SYNTAX: &str = "near-flow: a loop containing `.await` needs a bound on how many times it runs: \
     `#[max_iterations(N)]`";

/// Refused for a literal bound here, and for a constant one where the
/// compiler evaluates it (in `flows`).
pub(crate) const ZERO_LOOP_BOUND: &str = "near-flow: a loop with a `#[max_iterations]` bound of 0 never runs";
pub(crate) const ZERO_JOIN_BOUND: &str = "near-flow: a `join_all` with a bound of 0 joins no calls";

const NO_VALUE: &str =
    "near-flow: a loop with `#[max_iterations]` has no value, since it may stop at its bound; \
     assign the result to a variable declared before the loop, then `break`";

/// Removes `#[max_iterations(N)]` from `attrs`.
fn take_bound(attrs: &mut Vec<syn::Attribute>, loop_span: Span) -> syn::Result<Bound> {
    let i = attrs
        .iter()
        .position(|a| a.path().is_ident("max_iterations"))
        .ok_or_else(|| syn::Error::new(loop_span, BOUND_SYNTAX))?;
    let attr = attrs.remove(i);
    let count = attr.parse_args::<Expr>().map_err(|e| {
        syn::Error::new(e.span(), "near-flow: `max_iterations` takes one bound: `#[max_iterations(N)]`")
    })?;
    if matches!(Count::new(&count), Count::Lit(0)) {
        return Err(syn::Error::new_spanned(&count, ZERO_LOOP_BOUND));
    }
    Ok(Bound { count })
}

fn is_join(e: &Expr) -> bool {
    match e {
        Expr::Macro(m) => m.mac.path.segments.last().is_some_and(|s| s.ident == "join"),
        e => crate::call_sites::join_all_bound(e).is_some(),
    }
}

/// The span of a `break value` that leaves the loop labeled `label` (or the
/// unlabeled loop whose body is `body`).
fn break_value(body: &syn::Block, label: Option<&syn::Label>) -> Option<Span> {
    struct Finder<'a> {
        label: Option<&'a syn::Lifetime>,
        depth: usize,
        found: Option<Span>,
    }
    impl<'ast> syn::visit::Visit<'ast> for Finder<'_> {
        fn visit_expr(&mut self, e: &'ast Expr) {
            match e {
                Expr::Break(b) if b.expr.is_some() => {
                    let ours = match &b.label {
                        Some(l) => self.label.is_some_and(|ours| ours.ident == l.ident),
                        None => self.depth == 0,
                    };
                    if ours && self.found.is_none() {
                        self.found = Some(b.span());
                    }
                    syn::visit::visit_expr(self, e);
                }
                Expr::ForLoop(_) | Expr::While(_) | Expr::Loop(_) => {
                    self.depth += 1;
                    syn::visit::visit_expr(self, e);
                    self.depth -= 1;
                }
                Expr::Closure(_) | Expr::Async(_) => {}
                _ => syn::visit::visit_expr(self, e),
            }
        }
        fn visit_item(&mut self, _: &'ast syn::Item) {}
    }
    let mut f = Finder { label: label.map(|l| &l.name), depth: 0, found: None };
    syn::visit::visit_block(&mut f, body);
    f.found
}

/// Names bound by `let` statements in a loop body (not in closures or items).
fn body_bindings(body: &syn::Block) -> Vec<String> {
    struct Finder(Vec<String>);
    impl<'ast> syn::visit::Visit<'ast> for Finder {
        fn visit_local(&mut self, l: &'ast syn::Local) {
            self.0.extend(pattern_bindings(&l.pat).into_iter().map(|b| b.ident.to_string()));
            syn::visit::visit_local(self, l);
        }
        fn visit_expr_closure(&mut self, _: &'ast syn::ExprClosure) {}
        fn visit_item(&mut self, _: &'ast syn::Item) {}
    }
    let mut f = Finder(Vec::new());
    syn::visit::Visit::visit_block(&mut f, body);
    f.0
}

/// A statement that panics: `panic!` and its kin, or near-sdk's or std's
/// panicking functions by path (`env::panic_str`, `env::abort`,
/// `process::abort`, an imported `panic_str`), so that a contract's own
/// `abort` doesn't count.
fn panics(stmt: &Stmt) -> bool {
    panicking(stmt, true)
}

/// [`panics`], or with `known` false, a call to any function named
/// `panic_str` or `abort`, as [`diverges`] has always taken them.
fn panicking(stmt: &Stmt, known: bool) -> bool {
    match stmt {
        Stmt::Expr(Expr::Macro(m), _) => panicking_macro(&m.mac),
        Stmt::Expr(Expr::Call(c), _) => {
            let Expr::Path(p) = &*c.func else { return false };
            let names: Vec<String> = p.path.segments.iter().map(|s| s.ident.to_string()).collect();
            match names.as_slice() {
                [.., m, f]
                    if m == "env" && (f == "panic_str" || f == "abort") || m == "process" && f == "abort" =>
                {
                    true
                }
                [f] if f == "panic_str" => true,
                [.., f] => !known && (f == "panic_str" || f == "abort"),
                [] => false,
            }
        }
        Stmt::Macro(m) => panicking_macro(&m.mac),
        _ => false,
    }
}

/// `panic!` and its kin.
fn panicking_macro(m: &syn::Macro) -> bool {
    m.path.segments.last().is_some_and(|s| {
        matches!(s.ident.to_string().as_str(), "panic" | "unreachable" | "todo" | "unimplemented")
    })
}

/// Whether a segment whose own statements are `stmts` panics before it can
/// do anything else: a panicking statement before any that may leave.
fn panics_first(stmts: &[Stmt]) -> bool {
    for stmt in stmts {
        if panics(stmt) {
            return true;
        }
        if may_leave_stmt(stmt) {
            return false;
        }
    }
    false
}

/// Whether a statement can leave its block other than by running on:
/// `return`, `?`, `break`, `continue` or an `.await` anywhere in it, or a
/// macro call, which may expand to any of them (a `panic!`-like one
/// excepted).
fn may_leave_stmt(stmt: &Stmt) -> bool {
    struct Finder(bool);
    impl<'ast> syn::visit::Visit<'ast> for Finder {
        fn visit_expr(&mut self, e: &'ast Expr) {
            self.0 |= matches!(
                e,
                Expr::Return(_) | Expr::Try(_) | Expr::Break(_) | Expr::Continue(_) | Expr::Await(_)
            );
            syn::visit::visit_expr(self, e);
        }
        fn visit_macro(&mut self, m: &'ast syn::Macro) {
            self.0 |= !panicking_macro(m);
        }
    }
    let mut f = Finder(false);
    syn::visit::Visit::visit_stmt(&mut f, stmt);
    f.0
}

/// Whether a statement obviously diverges (`return`, `break`, `continue`,
/// `panic!`-like macros, `panic_str` and `abort`). Code after one isn't
/// lowered, so a call that returns after all fails to type-check rather
/// than going unmeasured.
fn diverges(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Expr(Expr::Return(_) | Expr::Break(_) | Expr::Continue(_), Some(_)) => true,
        Stmt::Expr(_, Some(_)) | Stmt::Macro(_) => panicking(stmt, false),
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

fn run_pass<'a>(
    params: &[Param],
    body: &syn::Block,
    rw: &'a Rewriter,
    opts: &'a Options<'a>,
    known: Option<HashSet<usize>>,
) -> (Lowerer<'a>, Vec<Segment>) {
    let mut l = Lowerer {
        vars: Vec::new(),
        carried_vars: HashSet::new(),
        known_carried: known,
        segments: Vec::new(),
        join_labels: Vec::new(),
        edges: Vec::new(),
        operands: Vec::new(),
        detaches: Vec::new(),
        panics: Vec::new(),
        bounds: Vec::new(),
        continuations: Vec::new(),
        outside_loops: BTreeSet::new(),
        carried: Vec::new(),
        loops: Vec::new(),
        loop_stack: Vec::new(),
        current: 0,
        awaits: 0,
        errors: Vec::new(),
        rw,
        opts,
    };
    let entry = l.alloc_segment();
    rw.segment.set(entry);
    let mut scope = Scope::default();
    let bindings: Vec<Binding> =
        params.iter().map(|p| Binding { ident: p.ident.clone(), mutable: p.mutable }).collect();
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
    l.panics[entry as usize] = panics_first(&body.stmts);
    code.extend(l.lower_block(body.stmts.clone(), &mut scope, &Cont::Tail, &BTreeSet::new()));
    l.segments[entry as usize] = Some(Segment { body: code, location: None });
    let segments = std::mem::take(&mut l.segments).into_iter().map(|s| s.expect("segment")).collect();
    (l, segments)
}

pub fn lower(params: &[Param], body: &syn::Block, rw: &Rewriter, opts: &Options) -> syn::Result<Lowered> {
    // Pass 1 finds which locals are carried; pass 2 emits witness bindings
    // for exactly those (binding every local would tie unrelated borrows to
    // the witnesses' lifetimes).
    let (pass1, _) = run_pass(params, body, rw, opts, None);
    crate::analysis::combine(pass1.errors)?;
    rw.forwards.borrow_mut().clear();
    rw.jumps.borrow_mut().clear();
    let (l, segments) = run_pass(params, body, rw, opts, Some(pass1.carried_vars));
    crate::analysis::combine(l.errors.clone())?;
    let (segments, uses_self): (Vec<Segment>, Vec<bool>) = segments
        .into_iter()
        .map(|seg| {
            let (body, uses) = replace_self(seg.body);
            let body =
                if uses { quote!(let __flow_self: &mut Self = __flow_this.get(); #body) } else { body };
            (Segment { body, location: seg.location }, uses)
        })
        .unzip();

    let mut witnesses: Vec<Ident> = l.known_carried.as_ref().unwrap().iter().map(|&id| witness(id)).collect();
    witnesses.sort();
    witnesses.extend((0..l.awaits).map(await_witness));
    let carried = l.carried.clone();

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

    let forwards = rw.forwards.borrow();
    let jumps = rw.jumps.borrow();
    let edges: Vec<Edges> = l
        .edges
        .iter()
        .enumerate()
        .map(|(n, (awaits, labels))| {
            let operand = l.operands[n].as_ref();
            let join_all = operand
                .and_then(crate::call_sites::join_all_bound)
                .and_then(Result::ok)
                .map(|e| Count::new(&e));
            let jumped = jumps.iter().filter(|(seg, _)| *seg as usize == n).map(|(_, label)| label);
            Edges {
                awaits: awaits.clone(),
                joins: labels
                    .iter()
                    .chain(jumped)
                    .map(|&label| l.join_labels[label].expect("join label"))
                    .collect(),
                forwards: forwards.get(&(n as u16)).cloned().unwrap_or_default(),
                calls: match (operand, &join_all) {
                    (Some(o), None) => {
                        crate::call_sites::awaited_calls(o).iter().map(crate::call_sites::call_site).collect()
                    }
                    _ => Vec::new(),
                },
                join_call: match (operand, &join_all) {
                    (Some(o), Some(_)) => crate::call_sites::join_call(o),
                    _ => CallSite::default(),
                },
                join_all,
                panics: l.panics[n],
                continuation: l.continuations[n].clone(),
                uses_self: uses_self[n],
                detached: l.detaches[n].clone(),
                code: format!(
                    "{} / {}",
                    segments[n].body,
                    operand.map(|o| o.to_token_stream().to_string()).unwrap_or_default()
                ),
            }
        })
        .collect();
    let loops = l
        .loops
        .iter()
        .map(|b| LoopInfo {
            head: b.head,
            exit: b.exit,
            count: b.count.clone(),
            body: (b.head..=b.body_end).collect(),
        })
        .collect();
    Ok(Lowered {
        loops,
        segments,
        edges,
        witnesses,
        carried,
        join_consts,
        bounds: l.bounds,
        outside_loops: l.outside_loops,
    })
}

/// The step function has no `self`: each `self` in a segment becomes
/// `__flow_self`, which the segment binds to the state when it uses it.
/// `self::` paths are left alone.
fn replace_self(tokens: TokenStream) -> (TokenStream, bool) {
    use proc_macro2::{Group, TokenTree};
    let mut out = Vec::new();
    let mut used = false;
    let mut iter = tokens.into_iter().peekable();
    while let Some(tt) = iter.next() {
        out.push(match tt {
            TokenTree::Ident(i) if i == "self" => {
                let path = matches!(iter.peek(), Some(TokenTree::Punct(p)) if p.as_char() == ':');
                if path {
                    TokenTree::Ident(i)
                } else {
                    used = true;
                    TokenTree::Ident(Ident::new("__flow_self", i.span()))
                }
            }
            TokenTree::Group(g) => {
                let (inner, u) = replace_self(g.stream());
                used |= u;
                let mut ng = Group::new(g.delimiter(), inner);
                ng.set_span(g.span());
                TokenTree::Group(ng)
            }
            other => other,
        });
    }
    (out.into_iter().collect(), used)
}
