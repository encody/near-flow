//! Gas reservations and the upfront budget, from the step graph and
//! `flow-gas.lock`. Gas settings written in the flow are runtime values:
//! profiling records them in the lockfile's bounds (ADR 0007).
//!
//! Loop bounds can be constant expressions only the compiler can evaluate, so
//! costs are built as [`G`] trees: rendered into `const` items for the
//! generated code, and evaluated here (constant bounds as 1) for compile-time
//! checks and messages.
//!
//! Sizes the budget charges (ADR 0002, C: the contract's state, the flow's
//! parameters and outcome, arguments, results, continuations) are bounds of
//! types only the compiler knows, or the state's length, so each is a
//! [`G::Send`] or [`G::Recv`] into a table the step function computes with
//! `near_flow::__private::bound`: every reservation is evaluated at run time,
//! from the table, by a generated function. The `const` items count sizes as
//! zero.
//!
//! A receipt inside loops reserves `A + Σ I_L × remaining_L` over its
//! enclosing loops: `A` is the cost of the rest of the flow if each enclosing
//! loop stopped after its current iteration, and `I_L` the cost of one more
//! iteration of loop `L` (its inner loops at their full bound). Costs are
//! computed in two modes that cut the jumps back to a loop's head:
//! [`Mode::Flow`] for `A`, where reaching a loop's head leaves it at once,
//! and [`Mode::Iteration`] for `I_L`, where reaching `L`'s head or exit ends
//! the iteration.

use std::collections::{BTreeMap, HashMap};

use near_flow_gas::costs::fees;
pub use near_flow_gas::costs::fees::{MAX_PREPAID_GAS, TGAS};
use near_flow_gas::costs::messages::{FINALIZE_ARGS_LEN, MAX_LINE, WRAP_ARGS_LEN};
use near_flow_gas::costs::prices;
use near_flow_profile::{layout_hex, FlowGas, Lockfile, StepGas};
use proc_macro2::{Ident, TokenStream};
use quote::{format_ident, quote};
use syn::Expr;

use crate::call_sites::CallSite;
use crate::lower::{Edges, LoopInfo};

use near_flow_gas::costs::defaults::{
    shared as shared_default, ENTRY as ENTRY_GAS, FINALIZE as FINALIZE_GAS, RESUME as RESUME_GAS,
};

/// Method name and argument bytes of the receipts near-flow creates, for
/// their fees (`costs::messages`); an external method's name at NEAR's
/// longest. A resume receipt's arguments, the continuation, are charged by
/// size.
const FINALIZE_ARGS: u64 = FINALIZE_ARGS_LEN as u64;
const NOTE_BYTES: u64 = "__flow_note".len() as u64 + MAX_LINE as u64;
const REJECT_BYTES: u64 = "__flow_reject".len() as u64 + MAX_LINE as u64;
const WRAP_BYTES: u64 = "__flow_wrap".len() as u64 + WRAP_ARGS_LEN as u64;
const METHOD_BYTES: u64 = fees::METHOD_BYTES;

/// Creating a call to another contract.
const CALL_FEE: u64 = fees::receipt(false, METHOD_BYTES);

/// The contract-wide receipts' static gas: their code, profiled from any
/// test that creates them (`flow-gas.lock`'s `note`, `reject` and `wrap`) or
/// near-flow's default for the contract's profiled code size, and the
/// longest line each logs, by size. Their code is near-flow's, the same in
/// every contract, so a default isn't a gap.
#[derive(Clone, Copy, Debug)]
pub struct Shared {
    pub note: u64,
    pub reject: u64,
    pub wrap: u64,
}

impl Shared {
    /// `max_code_size` is the contract's declared largest Wasm, used when
    /// no test recorded its size.
    pub fn from_lock(lock: &Lockfile, max_code_size: Option<u64>) -> Shared {
        const LINE: u64 = MAX_LINE as u64 * prices::LINE_BYTE;
        let default = shared_default(lock.code_size.or(max_code_size));
        Shared {
            note: lock.note.unwrap_or(default) + LINE,
            // Logged, then panicked with.
            reject: lock.reject.unwrap_or(default) + 2 * LINE,
            wrap: lock.wrap.unwrap_or(default) + LINE,
        }
    }

    /// Whether a default is planned for a contract of the protocol's
    /// largest size: one of the receipts is unprofiled, and neither a
    /// recorded nor a declared size is known.
    pub fn assumes_max_code_size(lock: &Lockfile, max_code_size: Option<u64>) -> bool {
        lock.code_size.is_none()
            && max_code_size.is_none()
            && (lock.note.is_none() || lock.reject.is_none() || lock.wrap.is_none())
    }

    /// `__flow_note`, which a flow ending may create: its static gas and
    /// creating it.
    pub fn note_cost(&self) -> u64 {
        self.note + fees::receipt(true, NOTE_BYTES)
    }

    /// `__flow_reject`, which the outermost finalizer may create.
    pub fn reject_cost(&self) -> u64 {
        self.reject + fees::receipt(true, REJECT_BYTES)
    }

    /// `__flow_wrap` after a forwarded call: its static gas, creating it and
    /// its wait for the call.
    pub fn wrap_cost(&self) -> u64 {
        self.wrap + fees::receipt(true, WRAP_BYTES) + fees::DEPENDENCY
    }
}

/// The contract's size caps (ADR 0002, C), in bytes, for sizes whose types
/// have no bound: `#[flow(max_result_len = .., max_args_len = ..,
/// max_continuation_len = ..)]`.
#[derive(Clone)]
pub struct SizeCaps {
    pub result: usize,
    pub args: usize,
    pub continuation: usize,
}

impl SizeCaps {
    fn args_size(&self, call: &CallSite) -> TokenStream {
        let (ext, cap) = (ext_bounds(call), self.args);
        quote!(::near_flow::__private::bound::args(#ext, #cap))
    }

    fn result_size(&self, call: &CallSite) -> TokenStream {
        let ext = if call.raw { quote!(::core::option::Option::None) } else { ext_bounds(call) };
        let cap = self.result;
        quote!(::near_flow::__private::bound::result(#ext, #cap))
    }
}

/// The sizes every flow's table starts with, as the step function computes
/// them: the contract's state, the flow's parameters and its outcome.
pub struct FlowSizes {
    pub state: TokenStream,
    pub params: TokenStream,
    pub outcome: TokenStream,
}

/// Where [`FlowSizes`] are in the table.
const STATE: usize = 0;
const PARAMS: usize = 1;
const OUTCOME: usize = 2;

fn ext_bounds(call: &CallSite) -> TokenStream {
    match &call.ext {
        Some(m) => {
            let b = m.bounds();
            quote!(::core::option::Option::Some(#b))
        }
        None => quote!(::core::option::Option::None),
    }
}

/// A loop's or `join_all`'s bound: a literal, or a constant expression only
/// the compiler can evaluate.
#[derive(Clone, Debug)]
pub enum Count {
    Lit(u64),
    Expr(Box<Expr>),
}

impl Count {
    pub fn new(e: &Expr) -> Count {
        match e {
            Expr::Lit(syn::ExprLit { lit: syn::Lit::Int(i), .. }) => {
                i.base10_parse().map(Count::Lit).unwrap_or_else(|_| Count::Expr(Box::new(e.clone())))
            }
            _ => Count::Expr(Box::new(e.clone())),
        }
    }

    pub fn tokens(&self) -> TokenStream {
        match self {
            Count::Lit(n) => quote!(#n),
            Count::Expr(e) => quote!(((#e) as u64)),
        }
    }

    /// Its value, counting a constant's, which isn't known here, as
    /// `constant`: 1 for a lower bound.
    fn counting(&self, constant: u64) -> u64 {
        match self {
            Count::Lit(n) => *n,
            Count::Expr(_) => constant,
        }
    }
}

pub use near_flow_gas::costs::tgas;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Mode {
    Flow,
    Iteration(usize),
}

#[derive(Clone)]
enum G {
    Lit(u64),
    Sum(Vec<G>),
    Max(Vec<G>),
    Times(Count, Box<G>),
    /// The cost of the receipt starting at this segment.
    Receipt(Mode, u16),
    /// The cost of one iteration of this loop.
    Loop(usize),
    /// What entry `n` of the sizes table costs the receipt sending it, and
    /// the one receiving it.
    Send(usize),
    Recv(usize),
    /// A term of the budget breakdown: shown with its value, not what it's
    /// made of. Labels change nothing the generated code computes.
    Term(String, Box<G>),
    /// A part of the breakdown shown with its value and then its terms.
    Group(String, Box<G>),
    /// What a call with `.reserve_depth::<N>()` reserves: `N + 1` levels,
    /// each the flow's minimum plus `level`, what the level burns outside
    /// it (ADR 0010). Counted in the full budget only: the minimum, and
    /// what receipts reserve, count it as 0.
    Depth {
        depth: u32,
        level: u64,
    },
}

/// How [`G::tokens`] renders references: to the `const` items (sizes as
/// zero) of the minimum, or of the full budget, or inside the generated
/// costs function, which computes the full budget's when given the minimum
/// `m`.
#[derive(Clone, Copy)]
enum Render<'a> {
    Const,
    Full,
    Runtime(&'a HashMap<Key, usize>),
}

/// A receipt's or a loop iteration's cost.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Key {
    Receipt(Mode, u16),
    Loop(usize),
}

impl G {
    /// The lockfile's bound, or `default` when unprofiled.
    fn bound(profiled: Option<u64>, default: u64) -> G {
        G::Lit(profiled.unwrap_or(default))
    }

    fn times(n: u64, g: G) -> G {
        G::Times(Count::Lit(n), Box::new(g))
    }

    /// A lower bound of the compiled value, counting constant bounds as 1.
    fn eval(&self, n: &Numbers) -> u64 {
        self.eval_counting(n, 1)
    }

    /// Its value with sizes as zero and constant bounds as `constant`.
    fn eval_counting(&self, n: &Numbers, constant: u64) -> u64 {
        match self {
            G::Lit(v) => *v,
            G::Sum(v) => v.iter().fold(0u64, |a, g| a.saturating_add(g.eval_counting(n, constant))),
            G::Max(v) => v.iter().map(|g| g.eval_counting(n, constant)).max().unwrap_or(0),
            G::Times(c, g) => c.counting(constant).saturating_mul(g.eval_counting(n, constant)),
            G::Receipt(mode, s) => n.receipts[&(*mode, *s)],
            G::Loop(l) => n.loops[l],
            G::Send(_) | G::Recv(_) | G::Depth { .. } => 0,
            G::Term(_, g) | G::Group(_, g) => g.eval_counting(n, constant),
        }
    }

    /// Whether it holds a [`G::Depth`].
    fn has_depth(&self) -> bool {
        match self {
            G::Depth { .. } => true,
            G::Sum(v) | G::Max(v) => v.iter().any(G::has_depth),
            G::Times(_, g) | G::Term(_, g) | G::Group(_, g) => g.has_depth(),
            _ => false,
        }
    }

    fn term(label: impl Into<String>, g: G) -> G {
        G::Term(label.into(), Box::new(g))
    }

    fn group(label: impl Into<String>, g: G) -> G {
        G::Group(label.into(), Box::new(g))
    }

    /// The tree as a `near_flow::__private::budget::Node`, for the native
    /// budget breakdown: references by their index in the costs table `at`.
    fn node(&self, at: &HashMap<Key, usize>) -> TokenStream {
        let b = quote!(::near_flow::__private::budget::Node);
        let boxed = |g: &G| {
            let g = g.node(at);
            quote!(::std::boxed::Box::new(#g))
        };
        match self {
            G::Lit(v) => quote!(#b::Lit(#v)),
            G::Sum(v) | G::Max(v) => {
                let kind = if matches!(self, G::Sum(_)) { quote!(Sum) } else { quote!(Max) };
                let v = v.iter().map(|g| g.node(at));
                quote!(#b::#kind(::std::vec![#(#v),*]))
            }
            G::Times(c, g) => {
                let (c, g) = (c.tokens(), boxed(g));
                quote!(#b::Times(#c, #g))
            }
            G::Receipt(mode, s) => {
                let i = at[&Key::Receipt(*mode, *s)];
                quote!(#b::Ref(#i))
            }
            G::Loop(l) => {
                let i = at[&Key::Loop(*l)];
                quote!(#b::Ref(#i))
            }
            G::Send(i) => quote!(#b::Send(#i)),
            G::Recv(i) => quote!(#b::Recv(#i)),
            // The breakdown is of the minimum.
            G::Depth { .. } => quote!(#b::Lit(0)),
            G::Term(label, g) => {
                let g = boxed(g);
                quote!(#b::Term(#label, #g))
            }
            G::Group(label, g) => {
                let g = boxed(g);
                quote!(#b::Group(#label, #g))
            }
        }
    }

    fn tokens(&self, names: &Names, render: Render) -> TokenStream {
        let p = quote!(::near_flow::__private);
        match self {
            G::Lit(v) if matches!(render, Render::Runtime(_)) => planned(*v),
            G::Lit(v) => quote!(#v),
            G::Sum(v) if v.is_empty() => quote!(0u64),
            G::Sum(v) => {
                let v = v.iter().map(|g| g.tokens(names, render));
                quote!(0u64 #(.saturating_add(#v))*)
            }
            G::Max(v) => v.iter().fold(quote!(0u64), |acc, g| {
                let g = g.tokens(names, render);
                quote!(#p::gas_max(#acc, #g))
            }),
            G::Times(c, g) => {
                let (c, g) = (c.tokens(), g.tokens(names, render));
                quote!((#c).saturating_mul(#g))
            }
            G::Receipt(mode, s) => match render {
                Render::Const => {
                    let c = names.receipt(*mode, *s);
                    quote!(Self::#c)
                }
                Render::Full => {
                    let c = names.full(&names.receipt(*mode, *s));
                    quote!(Self::#c)
                }
                Render::Runtime(at) => {
                    let i = at[&Key::Receipt(*mode, *s)];
                    quote!(c[#i])
                }
            },
            G::Loop(l) => match render {
                Render::Const => {
                    let c = names.iteration(*l);
                    quote!(Self::#c)
                }
                Render::Full => {
                    let c = names.full(&names.iteration(*l));
                    quote!(Self::#c)
                }
                Render::Runtime(at) => {
                    let i = at[&Key::Loop(*l)];
                    quote!(c[#i])
                }
            },
            G::Depth { depth, level } => {
                let levels = u64::from(*depth) + 1;
                match render {
                    Render::Const => quote!(0u64),
                    Render::Full => {
                        let minimum = names.minimum();
                        quote!((#levels).saturating_mul(Self::#minimum.saturating_add(#level)))
                    }
                    Render::Runtime(_) => {
                        let level = planned(*level);
                        quote!(m.map_or(0u64, |m| (#levels).saturating_mul(m.saturating_add(#level))))
                    }
                }
            }
            G::Send(i) | G::Recv(i) => match render {
                Render::Const | Render::Full => quote!(0u64),
                Render::Runtime(_) if matches!(self, G::Send(_)) => quote!(s[#i].send),
                Render::Runtime(_) => quote!(s[#i].recv),
            },
            G::Term(_, g) | G::Group(_, g) => g.tokens(names, render),
        }
    }
}

/// A number the code reads at run time, as [`near_flow::__private::Planned`]
/// keeps it: in a profiling build, the code is the same whatever the value.
fn planned(v: u64) -> TokenStream {
    quote!({
        static PLANNED: ::near_flow::__private::Planned = ::near_flow::__private::Planned::new(#v);
        PLANNED.get()
    })
}

#[derive(Default)]
struct Numbers {
    receipts: HashMap<(Mode, u16), u64>,
    loops: HashMap<usize, u64>,
}

/// Names of the generated gas constants, shared with the lowering's reserve
/// expressions.
pub struct Names<'a> {
    pub prefix: &'a str,
}

impl Names<'_> {
    fn receipt(&self, mode: Mode, s: u16) -> Ident {
        match mode {
            Mode::Flow => format_ident!("{}STEP{}", self.prefix, s),
            Mode::Iteration(l) => format_ident!("{}ITER{}_STEP{}", self.prefix, l, s),
        }
    }

    fn iteration(&self, l: usize) -> Ident {
        format_ident!("{}LOOP{}", self.prefix, l)
    }

    /// A cost's counterpart in the full budget (ADR 0010).
    fn full(&self, c: &Ident) -> Ident {
        format_ident!("{}FULL_{}", self.prefix, c.to_string().trim_start_matches(self.prefix))
    }

    /// The flow's minimum, with sizes as zero.
    fn minimum(&self) -> Ident {
        format_ident!("{}MINIMUM", self.prefix)
    }

    /// Whether a call reserves a depth, so the full budget differs from the
    /// minimum.
    pub fn has_depth(&self) -> Ident {
        format_ident!("{}HAS_DEPTH", self.prefix)
    }

    /// The index of a receipt's or loop iteration's cost in the costs
    /// function's result.
    pub fn receipt_at(&self, s: u16) -> Ident {
        format_ident!("{}STEP{}_AT", self.prefix, s)
    }

    pub fn iteration_at(&self, l: usize) -> Ident {
        format_ident!("{}LOOP{}_AT", self.prefix, l)
    }

    /// Where an `.await` into step `s` finds its sizes in the table: the
    /// continuation, then each call's arguments and result.
    pub fn sizes_at(&self, s: u16) -> Ident {
        format_ident!("{}SIZES{}", self.prefix, s)
    }

    pub fn sizes_end(&self, s: u16) -> Ident {
        format_ident!("{}SIZES{}_END", self.prefix, s)
    }
}

#[derive(Clone)]
struct StepPlan {
    finalize: G,
    /// Per call; or, for `join_all`, one value repeated `N` times.
    /// `None` where no test profiled the call: its own settings apply.
    calls: Vec<Option<u64>>,
    repeated: Option<(Count, Option<u64>)>,
    detached: Vec<Option<u64>>,
    forward: Option<u64>,
    /// Per awaited call, the depth it reserves, and its gas per level.
    depths: Vec<u32>,
    levels: Vec<Option<u64>>,
    layout: u64,
}

impl Default for StepPlan {
    fn default() -> Self {
        StepPlan {
            finalize: G::Lit(0),
            calls: Vec::new(),
            repeated: None,
            detached: Vec::new(),
            forward: None,
            depths: Vec::new(),
            levels: Vec::new(),
            layout: 0,
        }
    }
}

pub struct Plan {
    steps: Vec<StepPlan>,
    receipts: BTreeMap<(Mode, u16), G>,
    loops: BTreeMap<usize, G>,
    /// Receipts and loops, each after the ones its cost refers to.
    order: Vec<Key>,
    sizes: Vec<TokenStream>,
    await_sizes: BTreeMap<u16, (usize, usize)>,
    pub shared: Shared,
    numbers: Numbers,
    /// Unless the flow is unprofiled: what the lockfile (or its absence) has
    /// no bounds for.
    pub gaps: Vec<String>,
    /// Steps whose lockfile bounds are for different code.
    pub stale: Vec<u16>,
}

impl Plan {
    /// The budget with sizes as zero and constant bounds as 1.
    pub fn min_budget(&self) -> u64 {
        self.numbers.receipts[&(Mode::Flow, 0)].saturating_add(self.shared.reject_cost())
    }

    /// [`Plan::min_budget`] for messages, and what makes up the rest of the
    /// budget: ("at least 35.8 Tgas before sizes", "sizes").
    pub fn min_budget_shown(&self) -> (String, &'static str) {
        let mut shown = format!("at least {} before sizes", tgas(self.min_budget()));
        if self.counts_constant_bounds() {
            shown.push_str(", counting bounds written as constants as 1");
            (shown, "sizes or those bounds")
        } else {
            (shown, "sizes")
        }
    }

    /// Whether a bound written as a constant expression (`max_iterations`,
    /// `join_all`), which
    /// [`Plan::min_budget`] counts as 1, changes it: counted as
    /// [`u32::MAX`], the entry costs more. (A larger count can make a choice
    /// that lost win, so a small one isn't enough.)
    fn counts_constant_bounds(&self) -> bool {
        const HUGE: u64 = u32::MAX as u64;
        let mut n = Numbers::default();
        for key in &self.order {
            match *key {
                Key::Receipt(mode, s) => {
                    let value = self.receipts[&(mode, s)].eval_counting(&n, HUGE);
                    n.receipts.insert((mode, s), value);
                }
                Key::Loop(l) => {
                    let value = self.loops[&l].eval_counting(&n, HUGE);
                    n.loops.insert(l, value);
                }
            }
        }
        n.receipts[&(Mode::Flow, 0)] > self.numbers.receipts[&(Mode::Flow, 0)]
    }

    /// Whether a call reserves a depth (ADR 0010): the full budget differs
    /// from the minimum.
    pub fn has_depth(&self) -> bool {
        self.receipts.values().chain(self.loops.values()).any(G::has_depth)
    }

    /// `const` items for every receipt's and loop iteration's cost with
    /// sizes as zero, in the minimum and, if a call reserves a depth, in
    /// the full budget; where the costs function puts each with sizes, and
    /// where each `.await`'s sizes are in the table.
    pub fn cost_consts(&self, names: &Names) -> TokenStream {
        let depth = self.has_depth();
        let renders: &[Render] = if depth { &[Render::Const, Render::Full] } else { &[Render::Const] };
        let named = |c: Ident, render: Render| match render {
            Render::Full => names.full(&c),
            _ => c,
        };
        let receipts = renders.iter().flat_map(|&render| {
            self.receipts.iter().map(move |((mode, s), g)| {
                let c = named(names.receipt(*mode, *s), render);
                let g = g.tokens(names, render);
                quote!(const #c: u64 = #g;)
            })
        });
        let loops = renders.iter().flat_map(|&render| {
            self.loops.iter().map(move |(l, g)| {
                let c = named(names.iteration(*l), render);
                let g = g.tokens(names, render);
                quote!(const #c: u64 = #g;)
            })
        });
        let has_depth = names.has_depth();
        let minimum = names.minimum();
        let budget = self.budget(names);
        let flags = quote!(const #has_depth: bool = #depth; const #minimum: u64 = #budget;);
        let at = self.order.iter().enumerate().filter_map(|(i, key)| {
            let c = match key {
                Key::Receipt(Mode::Flow, s) => names.receipt_at(*s),
                Key::Receipt(Mode::Iteration(_), _) => return None,
                Key::Loop(l) => names.iteration_at(*l),
            };
            Some(quote!(const #c: usize = #i;))
        });
        let sizes = self.await_sizes.iter().map(|(s, (start, end))| {
            let (c, e) = (names.sizes_at(*s), names.sizes_end(*s));
            quote!(const #c: usize = #start; const #e: usize = #end;)
        });
        let mut out: TokenStream = receipts.chain(loops).chain(at).chain(sizes).collect();
        out.extend(flags);
        out
    }

    /// The sizes table, as the step function computes it.
    /// Statements setting the arguments of `awaits` in `__flow_sizes` to 0,
    /// for the entry's check before step 0 runs.
    pub fn without_args(&self, names: &Names, awaits: &[u16]) -> TokenStream {
        let each = awaits.iter().filter(|s| self.await_sizes.contains_key(s)).map(|s| {
            let (at, end) = (names.sizes_at(*s), names.sizes_end(*s));
            quote!(::near_flow::__private::bound::without_args(&mut __flow_sizes[Self::#at..Self::#end]);)
        });
        quote!(#(#each)*)
    }

    pub fn sizes(&self) -> TokenStream {
        let sizes = &self.sizes;
        quote!([#(#sizes),*])
    }

    /// A function from the sizes table to every receipt's and loop
    /// iteration's cost, at the `_AT` indices: in the minimum, or given
    /// the minimum, in the full budget.
    pub fn costs_fn(&self, names: &Names, ident: &Ident) -> TokenStream {
        let at: HashMap<Key, usize> = self.order.iter().enumerate().map(|(i, k)| (*k, i)).collect();
        let render = Render::Runtime(&at);
        let len = self.order.len();
        let lines = self.order.iter().enumerate().map(|(i, key)| {
            let g = match key {
                Key::Receipt(mode, s) => &self.receipts[&(*mode, *s)],
                Key::Loop(l) => &self.loops[l],
            };
            let g = g.tokens(names, render);
            quote!(c[#i] = #g;)
        });
        quote! {
            #[allow(unused_variables, clippy::all)]
            fn #ident(s: &[::near_flow::__private::bound::Size], m: ::core::option::Option<u64>) -> [u64; #len] {
                let mut c = [0u64; #len];
                #(#lines)*
                c
            }
        }
    }

    /// The prepaid gas the flow needs: its entry receipt, plus `__flow_reject`
    /// from the outermost finalizer; with sizes as zero.
    pub fn budget(&self, names: &Names) -> TokenStream {
        let entry = names.receipt(Mode::Flow, 0);
        let reject = self.shared.reject_cost();
        quote!(Self::#entry.saturating_add(#reject))
    }

    /// The prepaid gas that guarantees the depths calls reserve: the full
    /// budget, with sizes as zero. The minimum when no call reserves one.
    pub fn full_budget(&self, names: &Names) -> TokenStream {
        if !self.has_depth() {
            return self.budget(names);
        }
        let entry = names.full(&names.receipt(Mode::Flow, 0));
        let reject = self.shared.reject_cost();
        quote!(Self::#entry.saturating_add(#reject))
    }

    /// The labelled cost trees, for the native budget breakdown: an
    /// expression of type `near_flow::__private::budget::Plan`.
    pub fn breakdown(&self) -> TokenStream {
        let at: HashMap<Key, usize> = self.order.iter().enumerate().map(|(i, k)| (*k, i)).collect();
        let nodes = self.order.iter().map(|key| match key {
            Key::Receipt(mode, s) => self.receipts[&(*mode, *s)].node(&at),
            Key::Loop(l) => self.loops[l].node(&at),
        });
        let entry = at[&Key::Receipt(Mode::Flow, 0)];
        let reject = self.shared.reject_cost();
        quote!(::near_flow::__private::budget::Plan {
            nodes: ::std::vec![#(#nodes),*],
            entry: #entry,
            reject: #reject,
            params: #PARAMS,
        })
    }

    /// [`Plan::budget`] with sizes, from the costs function's result `costs`.
    pub fn runtime_budget(&self, names: &Names, costs: &Ident) -> TokenStream {
        let entry = names.receipt_at(0);
        let reject = planned(self.shared.reject_cost());
        quote!(#costs[Self::#entry].saturating_add(#reject))
    }

    /// `StepGas` values, per segment.
    pub fn step_gas(&self, names: &Names) -> Vec<TokenStream> {
        let render = Render::Const;
        self.steps
            .iter()
            .map(|s| {
                let finalize = s.finalize.tokens(names, render);
                let bound = |b: &Option<u64>| match b {
                    Some(b) => quote!(::core::option::Option::Some(#b)),
                    None => quote!(::core::option::Option::None),
                };
                let calls = match &s.repeated {
                    Some((count, g)) => {
                        let (count, g) = (count.tokens(), bound(g));
                        quote!(&[#g; #count as usize])
                    }
                    None => {
                        let calls = s.calls.iter().map(bound);
                        quote!(&[#(#calls),*])
                    }
                };
                let detached = s.detached.iter().map(bound);
                let forward = bound(&s.forward);
                let depths = &s.depths;
                let levels = s.levels.iter().map(bound);
                let layout = s.layout;
                // A profiling build enforces no call's bound: it leaves them
                // out, so that they don't change its data.
                quote!(::near_flow::__private::StepGas {
                    finalize: ::near_flow::__private::Planned::new(#finalize),
                    calls: if ::near_flow::__private::PROFILE { &[] } else { #calls },
                    detached: if ::near_flow::__private::PROFILE { &[] } else { &[#(#detached),*] },
                    forward: if ::near_flow::__private::PROFILE { ::core::option::Option::None } else { #forward },
                    depths: if ::near_flow::__private::PROFILE { &[] } else { &[#(#depths),*] },
                    levels: if ::near_flow::__private::PROFILE { &[] } else { &[#(#levels),*] },
                    layout: #layout,
                })
            })
            .collect()
    }
}

/// The segments reachable from `n` by jumps: its code and what it runs in the
/// same receipt.
fn joined(n: usize, edges: &[Edges]) -> Vec<usize> {
    let mut out = Vec::new();
    let mut stack = vec![n];
    while let Some(s) = stack.pop() {
        if !out.contains(&s) {
            out.push(s);
            stack.extend(edges[s].joins.iter().map(|&j| j as usize));
        }
    }
    out.sort_unstable();
    out
}

fn layout_hash(flow: &str, n: usize, edges: &[Edges]) -> u64 {
    let code: Vec<&str> = joined(n, edges).iter().map(|&s| edges[s].code.as_str()).collect();
    u64::from_le_bytes(crate::flows::fnv64(&format!("near-flow/{flow}/{n}/{}", code.join(" | "))))
}

/// What a receipt (or a loop iteration) runs before its next receipt
/// boundary.
struct Region {
    segments: Vec<usize>,
    /// Loops it enters and runs in full.
    entered: Vec<usize>,
}

struct Planner<'a> {
    edges: &'a [Edges],
    caps: SizeCaps,
    loops: &'a [LoopInfo],
    lock: Option<Option<&'a FlowGas>>,
    layouts: Vec<u64>,
    head_of: HashMap<usize, usize>,
    receipts: BTreeMap<(Mode, u16), G>,
    iterations: BTreeMap<usize, G>,
    order: Vec<Key>,
    numbers: Numbers,
    steps: Vec<StepPlan>,
    sizes: Vec<TokenStream>,
    await_sizes: BTreeMap<u16, (usize, usize)>,
    shared: Shared,
    /// This flow's resume and finalize method names' lengths.
    resume_bytes: u64,
    finalize_bytes: u64,
    detach_sizes: HashMap<(usize, usize), usize>,
    forward_sizes: HashMap<(usize, usize), usize>,
    /// Arguments of a call the plan can't see (measured, but not written).
    unseen_args: usize,
}

/// Receipt `n`, in messages.
fn who(n: usize) -> String {
    if n == 0 {
        "the entry".to_owned()
    } else {
        format!("step {n}")
    }
}

/// Where a bound came from, in the budget breakdown.
fn source(profiled: Option<u64>) -> &'static str {
    if profiled.is_some() {
        "profiled"
    } else {
        "unprofiled"
    }
}

/// How a call that reserves a depth reads in the budget breakdown: what it
/// reserves is passed down, outside the minimum the breakdown shows.
fn depth_source(depth: u32) -> String {
    format!("reserving {depth} nested level(s), passed down outside the minimum")
}

impl Count {
    /// How a loop's or join's bound reads in the budget breakdown.
    fn shown(&self) -> String {
        match self {
            Count::Lit(n) => n.to_string(),
            Count::Expr(e) => format!("`{}`", crate::flows::shown(&quote::ToTokens::to_token_stream(e))),
        }
    }
}

/// Receipt `n`'s own code, in messages.
fn receipt_label(n: usize) -> String {
    if n == 0 {
        "the entry receipt".to_owned()
    } else {
        format!("step {n}'s resume receipt")
    }
}

impl<'a> Planner<'a> {
    fn locked(&self, n: usize) -> Option<&'a StepGas> {
        self.lock.flatten()?.steps.get(&n.to_string())
    }

    fn profiled(&self, n: usize) -> Option<&'a StepGas> {
        let layout = layout_hex(self.layouts[n]);
        self.locked(n).filter(|s| s.layout.as_deref() == Some(layout.as_str()))
    }

    /// How many calls an `.await` into `a` makes, as written or as measured.
    fn call_count(&self, a: usize) -> usize {
        self.profiled(a).map_or(0, |s| s.calls.len()).max(self.edges[a].calls.len())
    }

    /// What a resume receipt into `n` spends receiving: decoding its
    /// continuation and its calls' results, at their bounds.
    fn received(&self, n: usize) -> G {
        let Some(&(base, end)) = self.await_sizes.get(&(n as u16)) else { return G::Lit(0) };
        let mut terms = vec![G::term("decoding its continuation", G::Recv(base))];
        match &self.edges[n].join_all {
            Some(count) => terms.push(G::term(
                format!("decoding the joined calls' results, {} of them", count.shown()),
                G::Times(count.clone(), Box::new(G::Recv(base + 2))),
            )),
            None => terms.extend(
                (base + 2..end)
                    .step_by(2)
                    .enumerate()
                    .map(|(i, at)| G::term(format!("decoding call {i}'s result"), G::Recv(at))),
            ),
        }
        G::Sum(terms)
    }

    /// Whether receipt `n` can load the contract's state: the entry always
    /// does (near-sdk loads it), a resume receipt when a segment it can run
    /// uses `self`.
    fn loads_state(&self, n: usize) -> bool {
        n == 0 || joined(n, self.edges).iter().any(|&s| self.edges[s].uses_self)
    }

    fn push_size(&mut self, size: TokenStream) -> usize {
        self.sizes.push(size);
        self.sizes.len() - 1
    }

    /// The sizes table: the [`FlowSizes`]; per `.await`, its continuation
    /// and each call's arguments and result (one pair for all the calls of a
    /// `join_all`); each detached and forwarded call's arguments.
    fn build_sizes(&mut self, flow: FlowSizes, resumed: &[bool]) {
        for (at, size) in [(STATE, flow.state), (PARAMS, flow.params), (OUTCOME, flow.outcome)] {
            assert_eq!(self.push_size(size), at);
        }
        let caps = self.caps.clone();
        for a in (0..self.edges.len()).filter(|&a| resumed[a]) {
            let continuation = self.edges[a].continuation.clone().unwrap_or_else(|| {
                let cap = caps.continuation;
                quote!(::near_flow::__private::bound::unbounded_continuation(#cap))
            });
            let base = self.push_size(continuation);
            let calls = if self.edges[a].join_all.is_some() {
                vec![self.edges[a].join_call.clone()]
            } else {
                (0..self.call_count(a))
                    .map(|i| self.edges[a].calls.get(i).cloned().unwrap_or_default())
                    .collect()
            };
            for call in calls {
                self.push_size(caps.args_size(&call));
                self.push_size(caps.result_size(&call));
            }
            self.await_sizes.insert(a as u16, (base, self.sizes.len()));
        }
        for seg in 0..self.edges.len() {
            for (i, call) in self.edges[seg].detached.clone().iter().enumerate() {
                let at = self.push_size(caps.args_size(call));
                self.detach_sizes.insert((seg, i), at);
            }
            for (i, call) in self.edges[seg].forwards.clone().iter().enumerate() {
                let at = self.push_size(caps.args_size(call));
                self.forward_sizes.insert((seg, i), at);
            }
        }
        self.unseen_args = self.push_size(caps.args_size(&CallSite::default()));
    }

    fn in_body(&self, l: usize, seg: usize) -> bool {
        self.loops[l].body.contains(&(seg as u16))
    }

    /// From `start`, follow jumps without crossing a receipt boundary. A
    /// loop's head is only crossed by leaving the loop, except at the start
    /// of an iteration; entering a loop from outside runs it in full.
    fn region(&self, origin: usize, start: usize, mode: Mode, iteration_start: bool) -> Region {
        let mut region = Region { segments: Vec::new(), entered: Vec::new() };
        let mut seen = Vec::new();
        let mut stack = vec![start];
        while let Some(seg) = stack.pop() {
            if seen.contains(&seg) {
                continue;
            }
            seen.push(seg);
            if let Some(&l) = self.head_of.get(&seg) {
                if !(iteration_start && seg == start) {
                    if mode == Mode::Iteration(l) {
                        continue;
                    }
                    if !self.in_body(l, origin) {
                        region.entered.push(l);
                    }
                    stack.push(self.loops[l].exit as usize);
                    continue;
                }
            }
            if let Mode::Iteration(l) = mode {
                if seg == self.loops[l].exit as usize {
                    continue;
                }
            }
            region.segments.push(seg);
            stack.extend(self.edges[seg].joins.iter().map(|&j| j as usize));
        }
        region
    }

    /// The cost of awaiting into segment `a` from a receipt that also
    /// detaches `detached` calls.
    fn await_option(&mut self, a: usize, mode: Mode, detached: usize) -> G {
        let there = self.profiled(a);
        let finalize_bound = there.and_then(|s| s.finalize);
        let finalize = G::bound(finalize_bound, FINALIZE_GAS);
        let receipt = self.receipt(mode, a as u16);
        // The finalizer passes the flow's outcome on, when it has ended.
        let passes = G::term("its finalizer passing the outcome on", G::Recv(OUTCOME));
        // The continuation travels as the resume's arguments and is decoded there.
        let base = self.await_sizes[&(a as u16)].0;
        // Creating the resume receipt, the finalizer, and the finalizer's wait.
        let created = fees::receipt(true, self.resume_bytes)
            + fees::receipt(true, self.finalize_bytes + FINALIZE_ARGS)
            + fees::DEPENDENCY;
        let mut path = vec![
            G::term(format!("its finalizer, {}", source(finalize_bound)), finalize.clone()),
            passes,
            G::term("creating its resume receipt and finalizer", G::Lit(created)),
            G::term("sending its continuation", G::Send(base)),
        ];
        match self.edges[a].join_all.clone() {
            Some(count) => {
                let n = count.shown();
                path.push(G::term(
                    format!("the joined calls' arguments and results, {n} of them"),
                    G::Times(count.clone(), Box::new(G::Sum(vec![G::Send(base + 1), G::Send(base + 2)]))),
                ));
                // Calls of one type: each gets the worst any of them used,
                // or reserves the deepest any of them did.
                let profiled = there.and_then(|s| s.calls.iter().flatten().copied().max());
                let depth = there.and_then(|s| s.depths.iter().copied().max()).unwrap_or(0);
                let level = there.and_then(|s| s.levels.iter().flatten().copied().max()).unwrap_or(0);
                let item = if depth > 0 { G::Depth { depth, level } } else { G::bound(profiled, 0) };
                if let Some(s) = there.filter(|_| depth > 0) {
                    self.steps[a].depths = s.depths.clone();
                    self.steps[a].levels = s.levels.clone();
                }
                let prebuilt = there.is_some_and(|s| !s.prebuilt.is_empty());
                path.push(G::term(
                    format!("creating the joined calls, {n} of them"),
                    G::Times(count.clone(), Box::new(G::Lit(CALL_FEE + fees::DEPENDENCY))),
                ));
                let each = if depth > 0 { depth_source(depth) } else { source(profiled).to_owned() };
                path.push(G::term(
                    format!("the joined calls, {each} each, {n} of them"),
                    G::Times(count.clone(), Box::new(item.clone())),
                ));
                if prebuilt {
                    // A weight share of unused gas, split among all calls.
                    path.push(G::term(
                        "the joined calls' share of unused gas (built with near-sdk)",
                        G::Sum(vec![
                            G::Times(count.clone(), Box::new(item.clone())),
                            G::times(detached as u64, item.clone()),
                        ]),
                    ));
                }
                self.steps[a].repeated = Some((count, profiled));
            }
            None => {
                let count = self.call_count(a);
                let profiled: Vec<Option<u64>> = (0..count).map(|i| there.and_then(|s| s.call(i))).collect();
                let depths: Vec<u32> = (0..count).map(|i| there.map_or(0, |s| s.depth(i))).collect();
                let items: Vec<G> = (0..count)
                    .map(|i| match depths[i] {
                        0 => G::bound(profiled[i], 0),
                        depth => G::Depth { depth, level: there.and_then(|s| s.level(i)).unwrap_or(0) },
                    })
                    .collect();
                let label = |i: usize| match depths[i] {
                    0 => source(profiled[i]).to_owned(),
                    depth => depth_source(depth),
                };
                if let Some(s) = there.filter(|_| depths.iter().any(|&d| d > 0)) {
                    self.steps[a].depths = s.depths.clone();
                    self.steps[a].levels = s.levels.clone();
                }
                for i in 0..count {
                    path.push(G::term(
                        format!("call {i}'s arguments and result"),
                        G::Sum(vec![G::Send(base + 1 + 2 * i), G::Send(base + 2 + 2 * i)]),
                    ));
                }
                let prebuilt = |i: usize| there.is_some_and(|s| s.prebuilt.contains(&i));
                let own: Vec<G> = (0..count)
                    .filter(|&i| !prebuilt(i))
                    .map(|i| G::term(format!("call {i}, {}", label(i)), items[i].clone()))
                    .collect();
                let shared: Vec<G> = (0..count).filter(|&i| prebuilt(i)).map(|i| items[i].clone()).collect();
                // Creating each call, and the resume's wait for it.
                path.push(G::term(
                    "creating the calls",
                    G::Lit(count as u64 * (CALL_FEE + fees::DEPENDENCY)),
                ));
                path.push(G::Sum(own));
                if !shared.is_empty() {
                    // Calls near-sdk built get only a weight share of the
                    // receipt's unused gas, split evenly among its calls.
                    path.push(G::term(
                        "calls built with near-sdk: their share of unused gas",
                        G::times((count + detached) as u64, G::Sum(shared)),
                    ));
                }
                self.steps[a].calls = profiled;
            }
        }
        self.steps[a].finalize = finalize;
        // The receipt resuming at `a` shows as its own group, after what
        // awaiting it costs this one.
        path.push(receipt);
        G::group(format!("awaiting into {}", who(a)), G::Sum(path))
    }

    /// What a region runs: detached calls, loops it enters, and the most
    /// expensive way it continues. `n` is the receipt it starts (for
    /// measured detached and forwarded calls).
    fn region_cost(
        &mut self,
        n: Option<usize>,
        region: &Region,
        mode: Mode,
    ) -> (G, Vec<Option<u64>>, Option<u64>) {
        let here = n.and_then(|n| self.profiled(n));
        let mut detached_sizes = Vec::new();
        let mut forward_sizes = Vec::new();
        for &seg in &region.segments {
            for i in 0..self.edges[seg].detached.len() {
                detached_sizes.push(self.detach_sizes[&(seg, i)]);
            }
            for i in 0..self.edges[seg].forwards.len() {
                forward_sizes.push(self.forward_sizes[&(seg, i)]);
            }
        }
        let awaits: Vec<u16> = region.segments.iter().flat_map(|&s| self.edges[s].awaits.clone()).collect();

        let detached_count = here.map_or(0, |s| s.detached.len()).max(detached_sizes.len());
        let detached_bounds: Vec<Option<u64>> =
            (0..detached_count).map(|i| here.and_then(|s| s.detached_call(i))).collect();
        let detached_items: Vec<G> = detached_bounds
            .iter()
            .enumerate()
            .map(|(i, &b)| G::term(format!("detached call {i}, {}", source(b)), G::bound(b, 0)))
            .collect();
        let mut options = Vec::new();
        for a in awaits {
            options.push(self.await_option(a as usize, mode, detached_count));
        }
        let forward_bound = here.and_then(|s| s.forward).filter(|_| !forward_sizes.is_empty());
        let forward = G::bound(forward_bound, 0);
        // Ending the flow here: its outcome, and the notes it may end with
        // (a loop's bound, a receipt near its reservation), reserved in every
        // build. An iteration's end isn't the flow's.
        let end = if mode == Mode::Flow {
            G::group(
                "ending the flow here",
                G::Sum(vec![
                    G::term("`__flow_note`, if it ends with a note", G::Lit(self.shared.note_cost())),
                    G::term("returning the outcome", G::Send(OUTCOME)),
                ]),
            )
        } else {
            G::Lit(0)
        };
        if !forward_sizes.is_empty() {
            // The forwarded call returns the outcome.
            let args = forward_sizes.iter().map(|&i| G::Send(i)).collect();
            let mut call = G::Sum(vec![
                G::term(format!("the call, {}", source(forward_bound)), forward.clone()),
                G::term("its arguments", G::Max(args)),
            ]);
            if here.is_some_and(|s| s.forward_prebuilt) {
                call = G::term(
                    "the call and its share of unused gas (built with near-sdk)",
                    G::times(1 + detached_count as u64, call),
                );
            }
            let mut option = vec![call, G::term("creating the call", G::Lit(CALL_FEE)), end.clone()];
            // Step 0 forwards directly; later steps through `__flow_wrap`,
            // which passes the outcome on.
            if n != Some(0) {
                option.extend([
                    G::term("`__flow_wrap`", G::Lit(self.shared.wrap_cost())),
                    G::term("`__flow_wrap` passing the outcome on", G::Recv(OUTCOME)),
                ]);
            }
            options.push(G::group("forwarding a call", G::Sum(option)));
        }
        options.push(end);
        let mut parts = vec![G::Sum(detached_items.clone())];
        parts.push(G::term("creating the detached calls", G::Lit(detached_count as u64 * CALL_FEE)));
        for i in 0..detached_count {
            let at = detached_sizes.get(i).copied().unwrap_or(self.unseen_args);
            parts.push(G::term(format!("detached call {i}'s arguments"), G::Send(at)));
        }
        for &l in &region.entered {
            let count = self.loops[l].count.clone();
            let iteration = self.iteration(l);
            parts.push(G::group(
                format!("a loop, at its bound of {} iterations", count.shown()),
                G::Times(count, Box::new(iteration)),
            ));
        }
        parts.push(G::Max(options));
        (G::Sum(parts), detached_bounds, forward_bound)
    }

    fn receipt(&mut self, mode: Mode, n: u16) -> G {
        let key = (mode, n);
        if !self.receipts.contains_key(&key) {
            let s = n as usize;
            let region = self.region(s, s, mode, false);
            let default = if s == 0 { ENTRY_GAS } else { RESUME_GAS };
            let profiled = self.profiled(s).and_then(|p| p.receipt);
            let burn = G::bound(profiled, default);
            let (rest, detached, forward) = self.region_cost(Some(s), &region, mode);
            // Every receipt reads the state's length; some load the state;
            // the entry decodes the flow's parameters. Segment 0 is only ever
            // the entry: the lowering allocates it first, so no `.await`
            // resumes there and no loop's head is segment 0.
            let mut own = vec![
                G::term(format!("its code, {}", source(profiled)), burn),
                G::term("reading the state's length", G::Send(STATE)),
            ];
            if self.loads_state(s) {
                own.push(G::term("loading and saving the state, with headroom", G::Recv(STATE)));
            }
            if s == 0 {
                // `near_flow::budget` completes this label with their bound
                // (`Plan::params`).
                own.push(G::term("decoding the parameters", G::Recv(PARAMS)));
            }
            let label = match mode {
                Mode::Flow => receipt_label(s),
                Mode::Iteration(_) => format!("{}, in the next iteration", receipt_label(s)),
            };
            let cost = G::group(label, G::Sum(vec![G::Sum(own), self.received(s), rest]));
            let value = cost.eval(&self.numbers);
            self.numbers.receipts.insert(key, value);
            self.receipts.insert(key, cost);
            self.order.push(Key::Receipt(mode, n));
            if mode == Mode::Flow {
                let step = &mut self.steps[s];
                step.detached = detached;
                step.forward = forward;
                step.layout = self.layouts[s];
            }
        }
        G::Receipt(mode, n)
    }

    /// What receipt `n`'s lockfile entry lacks.
    fn gaps(&self, n: usize) -> Vec<String> {
        let who = who(n);
        let Some(step) = self.profiled(n) else { return vec![format!("{who} (never profiled)")] };
        let region = self.region(n, n, Mode::Flow, false);
        let mut out = Vec::new();
        // A receipt that always panics reverts whatever it spent: only the
        // finalizer after it, and the calls before it, need bounds.
        let panics = self.edges[n].panics;
        if step.receipt.is_none() && !panics {
            out.push(receipt_label(n));
        }
        if n > 0 && step.finalize.is_none() {
            out.push(format!("{who}'s finalizer"));
        }
        if self.edges[n].join_all.is_some() {
            if step.calls.iter().all(Option::is_none) {
                out.push(format!("the calls {who} joins"));
            }
        } else {
            for i in 0..self.edges[n].calls.len() {
                if step.call(i).is_none() {
                    out.push(format!("call {i} that {who} resumes from"));
                }
            }
        }
        if panics {
            return out;
        }
        let detached: usize = region.segments.iter().map(|&g| self.edges[g].detached.len()).sum();
        for i in 0..detached {
            if step.detached_call(i).is_none() {
                out.push(format!("{who}'s detached call {i}"));
            }
        }
        let forwards = region.segments.iter().any(|&g| !self.edges[g].forwards.is_empty());
        if forwards && step.forward.is_none() {
            out.push(format!("{who}'s forwarded call"));
        }
        out
    }

    fn iteration(&mut self, l: usize) -> G {
        if !self.iterations.contains_key(&l) {
            let head = self.loops[l].head as usize;
            let region = self.region(head, head, Mode::Iteration(l), true);
            // The receipt that jumped to the head measured its code.
            let (cost, _, _) = self.region_cost(None, &region, Mode::Iteration(l));
            let cost = G::group("each iteration", cost);
            let value = cost.eval(&self.numbers);
            self.numbers.loops.insert(l, value);
            self.iterations.insert(l, cost);
            self.order.push(Key::Loop(l));
        }
        G::Loop(l)
    }
}

/// `lock` is the flow's lockfile entry: `None` for an unprofiled flow,
/// `Some(None)` with no lockfile, or one that has no entry for the flow.
pub fn plan(
    flow: &str,
    edges: &[Edges],
    loops: &[LoopInfo],
    lock: Option<Option<&FlowGas>>,
    shared: Shared,
    caps: SizeCaps,
    sizes: FlowSizes,
) -> Plan {
    let len = edges.len();
    let mut resumed = vec![false; len];
    for e in edges {
        for &a in &e.awaits {
            resumed[a as usize] = true;
        }
    }
    let mut planner = Planner {
        edges,
        caps,
        loops,
        lock,
        layouts: (0..len).map(|n| layout_hash(flow, n, edges)).collect(),
        head_of: loops.iter().enumerate().map(|(l, info)| (info.head as usize, l)).collect(),
        receipts: BTreeMap::new(),
        iterations: BTreeMap::new(),
        order: Vec::new(),
        numbers: Numbers::default(),
        steps: vec![StepPlan::default(); len],
        sizes: Vec::new(),
        await_sizes: BTreeMap::new(),
        shared,
        resume_bytes: format!("__flow_{flow}_resume").len() as u64,
        finalize_bytes: format!("__flow_{flow}_finalize").len() as u64,
        detach_sizes: HashMap::new(),
        forward_sizes: HashMap::new(),
        unseen_args: 0,
    };
    planner.build_sizes(sizes, &resumed);
    let mut stale = Vec::new();
    let mut gaps = Vec::new();
    // Later segments first, so a receipt's successors are computed before it.
    for n in (0..len).rev().filter(|&n| n == 0 || resumed[n]) {
        planner.receipt(Mode::Flow, n as u16);
        if planner.locked(n).is_some() && planner.profiled(n).is_none() {
            stale.push(n as u16);
        } else if lock.is_some() {
            gaps.push(planner.gaps(n));
        }
    }
    gaps.reverse();
    let gaps = gaps.concat();
    stale.reverse();
    Plan {
        steps: planner.steps,
        receipts: planner.receipts,
        loops: planner.iterations,
        order: planner.order,
        sizes: planner.sizes,
        await_sizes: planner.await_sizes,
        shared: planner.shared,
        numbers: planner.numbers,
        gaps,
        stale,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edges(awaits: &[u16], joins: &[u16], forwards: usize) -> Edges {
        Edges {
            awaits: awaits.to_vec(),
            joins: joins.to_vec(),
            forwards: vec![CallSite::default(); forwards],
            code: format!("{awaits:?}{joins:?}"),
            ..Default::default()
        }
    }

    /// As lowering records it: one call awaited into each resumed segment.
    fn graph(mut g: Vec<Edges>) -> Vec<Edges> {
        let targets: Vec<u16> = g.iter().flat_map(|e| e.awaits.clone()).collect();
        for a in targets {
            g[a as usize].calls = vec![CallSite::default()];
        }
        g
    }

    fn lock_step(edges: &[Edges], n: usize, step: StepGas) -> (String, StepGas) {
        let layout = layout_hex(layout_hash("f", n, edges));
        (n.to_string(), StepGas { layout: Some(layout), ..step })
    }

    /// The contract's caps; sizes count as zero in `min_budget`.
    const NO_CAPS: SizeCaps = SizeCaps { result: 0, args: 0, continuation: 0 };

    fn shared() -> Shared {
        Shared::from_lock(&Lockfile::new(), None)
    }

    fn flow_sizes() -> FlowSizes {
        FlowSizes { state: quote!(STATE), params: quote!(PARAMS), outcome: quote!(OUTCOME) }
    }
    /// Creating flow `f`'s resume receipt and finalizer, which waits for it.
    const CREATED: u64 = fees::receipt(true, "__flow_f_resume".len() as u64)
        + fees::receipt(true, "__flow_f_finalize".len() as u64 + FINALIZE_ARGS)
        + fees::DEPENDENCY;
    /// Creating a call the resume waits for.
    const CALL: u64 = CALL_FEE + fees::DEPENDENCY;
    /// An `.await` of one unprofiled call: its call, resume receipt and
    /// finalizer are created, and the resume step runs.
    const AWAIT: u64 = RESUME_GAS + FINALIZE_GAS + CREATED + CALL;
    #[allow(non_snake_case)]
    fn REJECT() -> u64 {
        shared().reject_cost()
    }
    /// `__flow_note`, which any flow may create as it ends.
    #[allow(non_snake_case)]
    fn NOTE() -> u64 {
        shared().note_cost()
    }

    #[test]
    fn shared_defaults_use_the_recorded_size_then_the_declared_one() {
        use near_flow_gas::costs::defaults::shared as default;
        let mut lock = Lockfile::new();
        let line = |s: Shared| s.note - MAX_LINE as u64 * prices::LINE_BYTE;
        assert_eq!(line(Shared::from_lock(&lock, None)), default(None));
        assert!(Shared::assumes_max_code_size(&lock, None));
        assert_eq!(line(Shared::from_lock(&lock, Some(300_000))), default(Some(300_000)));
        assert!(!Shared::assumes_max_code_size(&lock, Some(300_000)));
        lock.code_size = Some(200_000);
        assert_eq!(line(Shared::from_lock(&lock, Some(300_000))), default(Some(200_000)), "recorded wins");
        // All three profiled: no default is used, whatever the size.
        lock.code_size = None;
        (lock.note, lock.reject, lock.wrap) = (Some(1), Some(1), Some(1));
        assert!(!Shared::assumes_max_code_size(&lock, None));
    }

    #[test]
    fn defaults_take_the_most_expensive_path() {
        // 0 awaits into 1 or 2 (branches); 1 awaits again into 3.
        let g =
            graph(vec![edges(&[1, 2], &[], 0), edges(&[3], &[], 0), edges(&[], &[], 0), edges(&[], &[], 0)]);
        let p = plan("f", &g, &[], None, shared(), NO_CAPS, flow_sizes());
        assert_eq!(p.min_budget(), ENTRY_GAS + 2 * AWAIT + NOTE() + REJECT());
        assert!(p.gaps.is_empty() && p.stale.is_empty(), "{:?}", p.gaps);
    }

    #[test]
    fn joins_and_forwards_count_in_their_receipt() {
        // 0 awaits into 1; 1 jumps to join 2, which forwards.
        let g = graph(vec![edges(&[1], &[], 0), edges(&[], &[2], 0), edges(&[], &[], 1)]);
        let p = plan("f", &g, &[], None, shared(), NO_CAPS, flow_sizes());
        assert_eq!(p.min_budget(), ENTRY_GAS + AWAIT + CALL_FEE + shared().wrap_cost() + NOTE() + REJECT());
        assert_eq!(p.receipts.len(), 2, "the join starts no receipt");
    }

    #[test]
    fn lockfile_bounds_replace_defaults_and_prebuilt_calls_reserve_shares() {
        let g = graph(vec![edges(&[1], &[], 0), edges(&[], &[], 0)]);
        let mut flow = FlowGas::default();
        flow.steps.extend([
            lock_step(
                &g,
                0,
                StepGas { receipt: Some(2 * TGAS), detached: vec![Some(TGAS)], ..Default::default() },
            ),
            lock_step(
                &g,
                1,
                StepGas {
                    receipt: Some(TGAS),
                    finalize: Some(TGAS),
                    calls: vec![Some(4 * TGAS), Some(3 * TGAS)],
                    prebuilt: vec![1],
                    ..Default::default()
                },
            ),
        ]);
        let p = plan("f", &g, &[], Some(Some(&flow)), shared(), NO_CAPS, flow_sizes());
        // Entry + detached + own call + resume + finalizer + 3 shares (2 calls,
        // 1 detached) of the prebuilt call + reject, and the fees of the 5
        // receipts the entry creates.
        let expected = 2 * TGAS
            + TGAS
            + 4 * TGAS
            + TGAS
            + TGAS
            + 3 * (3 * TGAS)
            + NOTE()
            + REJECT()
            + CALL_FEE
            + 2 * CALL
            + CREATED;
        assert_eq!(p.min_budget(), expected);
        assert!(p.gaps.is_empty() && p.stale.is_empty(), "{:?}", p.gaps);
    }

    #[test]
    fn stale_and_missing_steps_are_reported() {
        let g = graph(vec![edges(&[1], &[], 0), edges(&[], &[], 0)]);
        let mut flow = FlowGas::default();
        flow.steps.insert(
            "1".into(),
            StepGas { layout: Some("0".into()), receipt: Some(TGAS), ..Default::default() },
        );
        let p = plan("f", &g, &[], Some(Some(&flow)), shared(), NO_CAPS, flow_sizes());
        assert_eq!(p.gaps, vec!["the entry (never profiled)".to_owned()]);
        assert_eq!(p.stale, vec![1]);
        assert_eq!(
            p.min_budget(),
            plan("f", &g, &[], None, shared(), NO_CAPS, flow_sizes()).min_budget(),
            "stale bounds are ignored"
        );
    }

    #[test]
    fn every_unmeasured_receipt_and_call_is_a_gap() {
        let mut g = graph(vec![edges(&[1], &[], 0), edges(&[], &[], 1)]);
        g[0].detached = vec![CallSite::default()];
        let mut flow = FlowGas::default();
        flow.steps.extend([
            lock_step(&g, 0, StepGas { receipt: Some(TGAS), ..Default::default() }),
            lock_step(&g, 1, StepGas { receipt: Some(TGAS), ..Default::default() }),
        ]);
        let p = plan("f", &g, &[], Some(Some(&flow)), shared(), NO_CAPS, flow_sizes());
        assert_eq!(
            p.gaps,
            [
                "the entry's detached call 0",
                "step 1's finalizer",
                "call 0 that step 1 resumes from",
                "step 1's forwarded call",
            ]
        );
    }

    /// A bound of 0 (an `exact_gas` of 0) is measured; `None` is not.
    #[test]
    fn a_bound_of_0_is_no_gap() {
        let mut g = graph(vec![edges(&[1], &[], 0), edges(&[], &[], 0)]);
        g[0].detached = vec![CallSite::default(), CallSite::default()];
        g[1].calls.push(CallSite::default());
        let mut flow = FlowGas::default();
        let entry = StepGas { receipt: Some(TGAS), detached: vec![Some(0), None], ..Default::default() };
        let resume = StepGas {
            receipt: Some(TGAS),
            finalize: Some(TGAS),
            calls: vec![Some(0), None],
            ..Default::default()
        };
        flow.steps.extend([lock_step(&g, 0, entry), lock_step(&g, 1, resume)]);
        let p = plan("f", &g, &[], Some(Some(&flow)), shared(), NO_CAPS, flow_sizes());
        assert_eq!(p.gaps, ["the entry's detached call 1", "call 1 that step 1 resumes from"]);
    }

    #[test]
    fn a_receipt_that_panics_needs_no_bound_but_its_finalizer_does() {
        let mut g = graph(vec![edges(&[1], &[], 0), edges(&[], &[], 0)]);
        g[1].panics = true;
        let mut flow = FlowGas::default();
        flow.steps.extend([lock_step(&g, 0, StepGas { receipt: Some(TGAS), ..Default::default() })]);
        flow.steps.insert(
            "1".into(),
            StepGas { layout: Some(layout_hex(layout_hash("f", 1, &g))), ..Default::default() },
        );
        let p = plan("f", &g, &[], Some(Some(&flow)), shared(), NO_CAPS, flow_sizes());
        assert_eq!(p.gaps, ["step 1's finalizer", "call 0 that step 1 resumes from"]);
    }

    #[test]
    fn a_join_reserves_its_worst_call_for_each_of_n() {
        let mut g = graph(vec![edges(&[1], &[], 0), edges(&[], &[], 0)]);
        g[1].calls.clear();
        g[1].join_all = Some(Count::Lit(3));
        let mut flow = FlowGas::default();
        flow.steps.extend([
            lock_step(&g, 0, StepGas { receipt: Some(TGAS), ..Default::default() }),
            lock_step(
                &g,
                1,
                StepGas {
                    receipt: Some(TGAS),
                    finalize: Some(TGAS),
                    calls: vec![Some(2 * TGAS), Some(4 * TGAS)],
                    ..Default::default()
                },
            ),
        ]);
        let p = plan("f", &g, &[], Some(Some(&flow)), shared(), NO_CAPS, flow_sizes());
        assert!(p.gaps.is_empty(), "{:?}", p.gaps);
        // Entry, resume, finalizer, 3 × (the worst call and creating it), and
        // the resume and finalizer receipts.
        let expected = TGAS + TGAS + TGAS + 3 * (4 * TGAS + CALL) + CREATED + NOTE() + REJECT();
        assert_eq!(p.min_budget(), expected);
    }

    /// A call that reserves a depth counts as 0 in the minimum, whatever
    /// its measured gas; the full budget reserves its levels (ADR 0010).
    #[test]
    fn a_call_that_reserves_a_depth_is_outside_the_minimum() {
        let g = graph(vec![edges(&[1], &[], 0), edges(&[], &[], 0)]);
        let lock = |call: StepGas| {
            let mut flow = FlowGas::default();
            flow.steps.extend([
                lock_step(&g, 0, StepGas { receipt: Some(TGAS), ..Default::default() }),
                lock_step(&g, 1, StepGas { receipt: Some(TGAS), finalize: Some(TGAS), ..call }),
            ]);
            flow
        };
        let deep = lock(StepGas {
            calls: vec![Some(40 * TGAS)],
            depths: vec![3],
            levels: vec![Some(TGAS)],
            ..Default::default()
        });
        let p = plan("f", &g, &[], Some(Some(&deep)), shared(), NO_CAPS, flow_sizes());
        assert!(p.gaps.is_empty(), "{:?}", p.gaps);
        assert!(p.has_depth());
        let flat = lock(StepGas { calls: vec![Some(0)], ..Default::default() });
        let q = plan("f", &g, &[], Some(Some(&flat)), shared(), NO_CAPS, flow_sizes());
        assert!(!q.has_depth());
        assert_eq!(p.min_budget(), q.min_budget(), "the depth call counts as 0");
        // The full budget's constants reserve 4 levels of the minimum and 1 Tgas.
        let consts = p.cost_consts(&Names { prefix: "F_" }).to_string();
        assert!(consts.contains("const F_FULL_STEP0"), "{consts}");
        assert!(consts
            .contains("(4u64) . saturating_mul (Self :: F_MINIMUM . saturating_add (1000000000000u64))"));
        assert!(!q.cost_consts(&Names { prefix: "F_" }).to_string().contains("FULL"));
    }

    #[test]
    fn sizes_are_charged_from_the_table_at_run_time() {
        let mut g = graph(vec![edges(&[1], &[], 0), edges(&[], &[], 0)]);
        g[0].detached = vec![CallSite::default()];
        let p = plan("f", &g, &[], None, shared(), NO_CAPS, flow_sizes());
        assert_eq!(
            p.min_budget(),
            plan(
                "f",
                &graph(vec![edges(&[1], &[], 0), edges(&[], &[], 0)]),
                &[],
                None,
                shared(),
                NO_CAPS,
                flow_sizes()
            )
            .min_budget()
                + CALL_FEE,
            "sizes count as zero at compile time"
        );
        // The state, the parameters, the outcome, the continuation, the
        // call's arguments and result, the detached call's arguments, and
        // arguments of calls the plan can't see.
        assert_eq!(p.sizes.len(), 8);
        let costs = p.costs_fn(&Names { prefix: "F_" }, &format_ident!("costs")).to_string();
        // Each receipt reads the state's length, and the entry loads the
        // state and decodes the parameters; the entry sends the
        // continuation, the call's arguments and result and the detached
        // call's arguments; the resume receives the continuation and the
        // result, and sends the outcome, which its finalizer passes on.
        for i in [0, 2, 3, 4, 5, 6] {
            assert!(costs.contains(&format!("s [{i}usize] . send")), "{costs}");
        }
        for i in [0, 1, 2, 3, 5] {
            assert!(costs.contains(&format!("s [{i}usize] . recv")), "{costs}");
        }
    }

    /// `for x in items { call(x).await }` lowers to: 0 jumps to head 1; the
    /// head awaits into 2 or exits to 3; 2 jumps back to the head.
    fn one_loop(n: u64) -> (Vec<Edges>, Vec<LoopInfo>) {
        let g =
            graph(vec![edges(&[], &[1], 0), edges(&[2], &[3], 0), edges(&[], &[1], 0), edges(&[], &[], 0)]);
        let info = LoopInfo { head: 1, exit: 3, count: Count::Lit(n), body: vec![1, 2] };
        (g, vec![info])
    }

    #[test]
    fn a_loop_costs_its_bound_times_one_iteration() {
        let (g, loops) = one_loop(10);
        let p = plan("f", &g, &loops, None, shared(), NO_CAPS, flow_sizes());
        assert_eq!(p.min_budget(), ENTRY_GAS + 10 * AWAIT + NOTE() + REJECT());
        // Inside the loop, a step reserves the rest of the flow with no more
        // iterations (here, the trace note at its end); each remaining
        // iteration adds one iteration's cost.
        let consts = p.cost_consts(&Names { prefix: "F_" }).to_string();
        assert!(consts.contains("const F_STEP2"), "{consts}");
        assert!(consts.contains("const F_LOOP0"), "{consts}");
        assert_eq!(p.numbers.receipts[&(Mode::Flow, 2)], RESUME_GAS + NOTE());
        assert_eq!(p.numbers.loops[&0], AWAIT);
    }

    #[test]
    fn nested_loops_multiply() {
        // 0 → head 1 (outer); 1 → head 2 (inner) entered; inner awaits into 3,
        // which jumps back to 2; inner exits to 4, which jumps back to 1;
        // outer exits to 5.
        let g = graph(vec![
            edges(&[], &[1], 0),
            edges(&[], &[2, 5], 0),
            edges(&[3], &[4], 0),
            edges(&[], &[2], 0),
            edges(&[], &[1], 0),
            edges(&[], &[], 0),
        ]);
        let loops = vec![
            LoopInfo { head: 1, exit: 5, count: Count::Lit(3), body: vec![1, 2, 3, 4] },
            LoopInfo { head: 2, exit: 4, count: Count::Lit(4), body: vec![2, 3] },
        ];
        let p = plan("f", &g, &loops, None, shared(), NO_CAPS, flow_sizes());
        assert_eq!(p.min_budget(), ENTRY_GAS + 3 * 4 * AWAIT + NOTE() + REJECT());
    }
}
