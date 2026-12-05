//! Gas reservations and the upfront budget, from the step graph,
//! `flow-gas.lock` and the gas settings written in the flow.
//!
//! Gas settings and loop bounds can be constant expressions only the compiler
//! can evaluate, so costs are built as [`G`] trees: rendered into `const`
//! items for the generated code, and evaluated here (settings as zero,
//! constant bounds as 1) for compile-time checks and messages.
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

use near_flow_profile::{layout_hex, FlowGas, StepGas};
use proc_macro2::{Ident, TokenStream};
use quote::{format_ident, quote};
use syn::Expr;

use crate::hints::CallGas;
use crate::lower::{Edges, LoopInfo};

pub const TGAS: u64 = 1_000_000_000_000;

// Mirrors `near_flow::config`; keep them in sync.
const ENTRY_GAS: u64 = 10 * TGAS;
const RESUME_GAS: u64 = 10 * TGAS;
const FINALIZE_GAS: u64 = 8 * TGAS;
const WRAP_GAS: u64 = 3 * TGAS;
const REJECT_GAS: u64 = 3 * TGAS;
const NOTE_GAS: u64 = 3 * TGAS;
const RECEIPT_GAS: u64 = TGAS;

/// The protocol's `max_total_prepaid_gas` (1 PGas since protocol version 83).
pub const MAX_PREPAID_GAS: u64 = 1000 * TGAS;

/// A loop's or `join_at_most`'s bound: a literal, or a constant expression only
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

    /// A constant's value isn't known here: count it as 1, a lower bound.
    fn lower_bound(&self) -> u64 {
        match self {
            Count::Lit(n) => *n,
            Count::Expr(_) => 1,
        }
    }
}

pub fn tgas(gas: u64) -> String {
    format!("{:.1} Tgas", gas as f64 / TGAS as f64)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Mode {
    Flow,
    Iteration(usize),
}

#[derive(Clone)]
enum G {
    Lit(u64),
    /// The profiled bound raised to the sum of the hints; the hints alone, or
    /// `default`, when unprofiled.
    Floor {
        profiled: Option<u64>,
        hints: Vec<Expr>,
        default: u64,
    },
    /// The sum of `gas_override` values.
    Exact(Vec<Expr>),
    Sum(Vec<G>),
    Max(Vec<G>),
    Times(Count, Box<G>),
    /// The cost of the receipt starting at this segment.
    Receipt(Mode, u16),
    /// The cost of one iteration of this loop.
    Loop(usize),
}

impl G {
    fn floor(profiled: Option<u64>, hints: impl IntoIterator<Item = Expr>, default: u64) -> G {
        G::Floor { profiled, hints: hints.into_iter().collect(), default }
    }

    fn call(profiled: Option<u64>, gas: &CallGas) -> G {
        let base = match &gas.exact {
            Some(e) => G::Exact(vec![e.clone()]),
            None => G::floor(profiled, gas.hint.clone(), 0),
        };
        match &gas.fixed {
            Some(f) => G::Max(vec![base, G::Exact(vec![f.clone()])]),
            None => base,
        }
    }

    fn times(n: u64, g: G) -> G {
        G::Times(Count::Lit(n), Box::new(g))
    }

    /// A lower bound of the compiled value.
    fn eval(&self, n: &Numbers) -> u64 {
        match self {
            G::Lit(v) => *v,
            G::Floor { profiled, hints, default } => {
                profiled.unwrap_or(if hints.is_empty() { *default } else { 0 })
            }
            G::Exact(_) => 0,
            G::Sum(v) => v.iter().fold(0u64, |a, g| a.saturating_add(g.eval(n))),
            G::Max(v) => v.iter().map(|g| g.eval(n)).max().unwrap_or(0),
            G::Times(c, g) => c.lower_bound().saturating_mul(g.eval(n)),
            G::Receipt(mode, s) => n.receipts[&(*mode, *s)],
            G::Loop(l) => n.loops[l],
        }
    }

    fn tokens(&self, names: &Names) -> TokenStream {
        let p = quote!(::near_flow::__private);
        match self {
            G::Lit(v) => quote!(#v),
            G::Floor { profiled, hints, default } => {
                let profiled = match profiled {
                    Some(v) => quote!(::core::option::Option::Some(#v)),
                    None => quote!(::core::option::Option::None),
                };
                let hints = if hints.is_empty() {
                    quote!(::core::option::Option::None)
                } else {
                    let sum = gas_sum(hints);
                    quote!(::core::option::Option::Some(#sum))
                };
                quote!(#p::gas_floor(#profiled, #hints, #default))
            }
            G::Exact(v) => gas_sum(v),
            G::Sum(v) if v.is_empty() => quote!(0u64),
            G::Sum(v) => {
                let v = v.iter().map(|g| g.tokens(names));
                quote!(0u64 #(.saturating_add(#v))*)
            }
            G::Max(v) => v.iter().fold(quote!(0u64), |acc, g| {
                let g = g.tokens(names);
                quote!(#p::gas_max(#acc, #g))
            }),
            G::Times(c, g) => {
                let (c, g) = (c.tokens(), g.tokens(names));
                quote!((#c).saturating_mul(#g))
            }
            G::Receipt(mode, s) => {
                let c = names.receipt(*mode, *s);
                quote!(Self::#c)
            }
            G::Loop(l) => {
                let c = names.iteration(*l);
                quote!(Self::#c)
            }
        }
    }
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
}

#[derive(Clone)]
struct StepPlan {
    finalize: G,
    /// Per call; or, for `join_at_most`, one value repeated `N` times.
    calls: Vec<G>,
    repeated: Option<(Count, G)>,
    detached: Vec<G>,
    forward: G,
    layout: u64,
    hint: G,
}

impl Default for StepPlan {
    fn default() -> Self {
        StepPlan {
            finalize: G::Lit(0),
            calls: Vec::new(),
            repeated: None,
            detached: Vec::new(),
            forward: G::Lit(0),
            layout: 0,
            hint: G::Lit(0),
        }
    }
}

pub struct Plan {
    steps: Vec<StepPlan>,
    receipts: BTreeMap<(Mode, u16), G>,
    loops: BTreeMap<usize, G>,
    numbers: Numbers,
    /// Unless gas is manual: what the lockfile (or its absence) has no bounds
    /// for and no gas setting stands in for.
    pub gaps: Vec<String>,
    /// Steps whose lockfile bounds are for different code.
    pub stale: Vec<u16>,
    /// Every override of an item the lockfile measured: the build warns when
    /// one is below the measurement.
    pub override_checks: Vec<OverrideCheck>,
    /// Awaited, forwarded and detached calls with no `.gas(..)`,
    /// `.gas_hint(..)` or `.gas_override(..)`.
    pub unset_calls: usize,
}

impl Plan {
    /// The budget with every gas setting as zero and constant bounds as 1.
    pub fn min_budget(&self) -> u64 {
        self.numbers.receipts[&(Mode::Flow, 0)].saturating_add(REJECT_GAS + RECEIPT_GAS)
    }

    /// `const` items for every receipt's and loop iteration's cost.
    pub fn cost_consts(&self, names: &Names) -> TokenStream {
        let receipts = self.receipts.iter().map(|((mode, s), g)| {
            let c = names.receipt(*mode, *s);
            let g = g.tokens(names);
            quote!(const #c: u64 = #g;)
        });
        let loops = self.loops.iter().map(|(l, g)| {
            let c = names.iteration(*l);
            let g = g.tokens(names);
            quote!(const #c: u64 = #g;)
        });
        receipts.chain(loops).collect()
    }

    /// The prepaid gas the flow needs: its entry receipt, plus `__flow_reject`
    /// from the outermost finalizer.
    pub fn budget(&self, names: &Names) -> TokenStream {
        let entry = names.receipt(Mode::Flow, 0);
        let reject = REJECT_GAS + RECEIPT_GAS;
        quote!(Self::#entry.saturating_add(#reject))
    }

    /// `StepGas` values, per segment.
    pub fn step_gas(&self, names: &Names) -> Vec<TokenStream> {
        self.steps
            .iter()
            .map(|s| {
                let finalize = s.finalize.tokens(names);
                let calls = match &s.repeated {
                    Some((count, g)) => {
                        let (count, g) = (count.tokens(), g.tokens(names));
                        quote!(&[#g; #count as usize])
                    }
                    None => {
                        let calls = s.calls.iter().map(|g| g.tokens(names));
                        quote!(&[#(#calls),*])
                    }
                };
                let detached = s.detached.iter().map(|g| g.tokens(names));
                let forward = s.forward.tokens(names);
                let layout = s.layout;
                let hint = s.hint.tokens(names);
                quote!(::near_flow::__private::StepGas {
                    finalize: #finalize,
                    calls: #calls,
                    detached: &[#(#detached),*],
                    forward: #forward,
                    layout: #layout,
                    hint: #hint,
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
    loops: &'a [LoopInfo],
    lock: Option<Option<&'a FlowGas>>,
    layouts: Vec<u64>,
    head_of: HashMap<usize, usize>,
    receipts: BTreeMap<(Mode, u16), G>,
    iterations: BTreeMap<usize, G>,
    numbers: Numbers,
    steps: Vec<StepPlan>,
    override_checks: Vec<OverrideCheck>,
}

/// Overrides of an item the lockfile measured, which the compiler compares
/// with the measurement: their values can be any constant expression.
#[derive(Clone)]
pub struct OverrideCheck {
    pub what: String,
    pub overrides: Vec<Expr>,
    pub measured: u64,
}

/// Receipt `n`, in messages.
fn who(n: usize) -> String {
    if n == 0 {
        "the entry".to_owned()
    } else {
        format!("step {n}")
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
    /// Records overrides of an item the lockfile measured, for the build to
    /// compare. Plans in several modes visit an item more than once.
    fn check_override(&mut self, what: impl FnOnce() -> String, overrides: &[Expr], measured: Option<u64>) {
        let (Some(measured), false) = (measured, overrides.is_empty()) else { return };
        let what = what();
        if !self.override_checks.iter().any(|c| c.what == what) {
            self.override_checks.push(OverrideCheck { what, overrides: overrides.to_vec(), measured });
        }
    }

    fn locked(&self, n: usize) -> Option<&'a StepGas> {
        self.lock.flatten()?.steps.get(&n.to_string())
    }

    fn profiled(&self, n: usize) -> Option<&'a StepGas> {
        let layout = layout_hex(self.layouts[n]);
        self.locked(n).filter(|s| s.layout.as_deref() == Some(layout.as_str()))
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
        let settings = self.edges[a].calls.clone();
        let finalize = G::floor(there.and_then(|s| s.finalize), [], FINALIZE_GAS);
        let receipt = self.receipt(mode, a as u16);
        let mut path = vec![receipt, finalize.clone(), G::Lit(2 * RECEIPT_GAS)];
        match self.edges[a].join_at_most.clone() {
            Some(count) => {
                // Calls of one type: each gets the worst any of them used, or
                // the settings written on the call the join is built from.
                let worst = there.and_then(|s| s.calls.iter().copied().max());
                let settings = self.edges[a].join_call.clone();
                self.check_override(
                    || format!("the calls {} joins", who(a)),
                    settings.exact.as_slice(),
                    worst,
                );
                let item = G::call(worst, &settings);
                let prebuilt = there.is_some_and(|s| !s.prebuilt.is_empty());
                path.push(G::Times(count.clone(), Box::new(G::Lit(RECEIPT_GAS))));
                path.push(G::Times(count.clone(), Box::new(item.clone())));
                if prebuilt {
                    // A weight share of unused gas, split among all calls.
                    path.push(G::Times(count.clone(), Box::new(item.clone())));
                    path.push(G::times(detached as u64, item.clone()));
                }
                self.steps[a].repeated = Some((count, item));
            }
            None => {
                let count = there.map_or(0, |s| s.calls.len()).max(settings.len());
                let items: Vec<G> = (0..count)
                    .map(|i| {
                        G::call(
                            there.and_then(|s| s.calls.get(i).copied()),
                            &settings.get(i).cloned().unwrap_or_default(),
                        )
                    })
                    .collect();
                for (i, call) in settings.iter().enumerate() {
                    let measured = there.and_then(|s| s.calls.get(i).copied());
                    let what = || format!("call {i} that {} resumes from", who(a));
                    self.check_override(what, call.exact.as_slice(), measured);
                }
                let prebuilt = |i: usize| there.is_some_and(|s| s.prebuilt.contains(&i));
                let own: Vec<G> = (0..count).filter(|&i| !prebuilt(i)).map(|i| items[i].clone()).collect();
                let shared: Vec<G> = (0..count).filter(|&i| prebuilt(i)).map(|i| items[i].clone()).collect();
                path.push(G::Lit(count as u64 * RECEIPT_GAS));
                path.push(G::Sum(own));
                if !shared.is_empty() {
                    // Calls near-sdk built get only a weight share of the
                    // receipt's unused gas, split evenly among its calls.
                    path.push(G::times((count + detached) as u64, G::Sum(shared)));
                }
                self.steps[a].calls = items;
            }
        }
        self.steps[a].finalize = finalize;
        G::Sum(path)
    }

    /// What a region runs: detached calls, loops it enters, and the most
    /// expensive way it continues. `n` is the receipt it starts (for
    /// measured detached and forwarded calls).
    fn region_cost(&mut self, n: Option<usize>, region: &Region, mode: Mode) -> (G, Vec<G>, G) {
        let here = n.and_then(|n| self.profiled(n));
        let detached: Vec<CallGas> =
            region.segments.iter().flat_map(|&s| self.edges[s].detached.clone()).collect();
        let forwards: Vec<CallGas> =
            region.segments.iter().flat_map(|&s| self.edges[s].forwards.clone()).collect();
        let awaits: Vec<u16> = region.segments.iter().flat_map(|&s| self.edges[s].awaits.clone()).collect();

        let measured_detached = here.map(|s| s.detached.as_slice()).unwrap_or_default();
        let detached_count = measured_detached.len().max(detached.len());
        let detached_items: Vec<G> = (0..detached_count)
            .map(|i| {
                G::call(measured_detached.get(i).copied(), &detached.get(i).cloned().unwrap_or_default())
            })
            .collect();

        if let Some(s) = n {
            for (i, call) in detached.iter().enumerate() {
                let measured = measured_detached.get(i).copied();
                self.check_override(
                    || format!("{}'s detached call {i}", who(s)),
                    call.exact.as_slice(),
                    measured,
                );
            }
            for call in &forwards {
                let measured = here.and_then(|h| h.forward);
                self.check_override(
                    || format!("{}'s forwarded call", who(s)),
                    call.exact.as_slice(),
                    measured,
                );
            }
        }
        let mut options = Vec::new();
        for a in awaits {
            options.push(self.await_option(a as usize, mode, detached_count));
        }
        let forward = forwards
            .iter()
            .map(|g| G::call(here.and_then(|s| s.forward), g))
            .reduce(|a, b| G::Max(vec![a, b]))
            .unwrap_or(G::Lit(0));
        // A flow may end with notes (a loop's bound, a receipt near its
        // reservation): `__flow_note`'s gas, its fee, and creating it.
        // Reserved in every build.
        let note = if mode == Mode::Flow { NOTE_GAS + 2 * RECEIPT_GAS } else { 0 };
        if !forwards.is_empty() {
            let mut call = forward.clone();
            if here.is_some_and(|s| s.forward_prebuilt) {
                call = G::times(1 + detached_count as u64, call);
            }
            // Step 0 forwards directly; later steps through `__flow_wrap`.
            options.push(if n == Some(0) {
                G::Sum(vec![call, G::Lit(RECEIPT_GAS + note)])
            } else {
                G::Sum(vec![call, G::Lit(WRAP_GAS + 2 * RECEIPT_GAS + note)])
            });
        }
        options.push(G::Lit(note));
        let mut parts = vec![G::Sum(detached_items.clone()), G::Lit(detached_count as u64 * RECEIPT_GAS)];
        for &l in &region.entered {
            let count = self.loops[l].count.clone();
            let iteration = self.iteration(l);
            parts.push(G::Times(count, Box::new(iteration)));
        }
        parts.push(G::Max(options));
        (G::Sum(parts), detached_items, forward)
    }

    fn receipt(&mut self, mode: Mode, n: u16) -> G {
        let key = (mode, n);
        if !self.receipts.contains_key(&key) {
            let s = n as usize;
            let region = self.region(s, s, mode, false);
            let hints: Vec<Expr> =
                region.segments.iter().flat_map(|&g| self.edges[g].hints.clone()).collect();
            let overrides: Vec<Expr> =
                region.segments.iter().flat_map(|&g| self.edges[g].overrides.clone()).collect();
            let default = if s == 0 { ENTRY_GAS } else { RESUME_GAS };
            let measured = self.profiled(s).and_then(|p| p.receipt);
            self.check_override(|| receipt_label(s), &overrides, measured);
            let burn = if overrides.is_empty() {
                G::floor(self.profiled(s).and_then(|p| p.receipt), hints.clone(), default)
            } else {
                G::Exact(overrides)
            };
            let (rest, detached, forward) = self.region_cost(Some(s), &region, mode);
            let cost = G::Sum(vec![burn, rest]);
            let value = cost.eval(&self.numbers);
            self.numbers.receipts.insert(key, value);
            self.receipts.insert(key, cost);
            if mode == Mode::Flow {
                let step = &mut self.steps[s];
                step.detached = detached;
                step.forward = forward;
                step.layout = self.layouts[s];
                step.hint = G::floor(None, hints, 0);
            }
        }
        G::Receipt(mode, n)
    }

    /// What receipt `n`'s lockfile entry lacks, where no gas setting stands
    /// in for a measurement.
    fn gaps(&self, n: usize) -> Vec<String> {
        let who = who(n);
        let Some(step) = self.profiled(n) else { return vec![format!("{who} (never profiled)")] };
        let measured = |v: Option<u64>| v.is_some_and(|g| g > 0);
        let region = self.region(n, n, Mode::Flow, false);
        let set_here = region
            .segments
            .iter()
            .any(|&g| !self.edges[g].hints.is_empty() || !self.edges[g].overrides.is_empty());
        let mut out = Vec::new();
        // A receipt that always panics reverts whatever it spent: only the
        // finalizer after it, and the calls before it, need bounds.
        let panics = self.edges[n].panics;
        if !measured(step.receipt) && !set_here && !panics {
            out.push(receipt_label(n));
        }
        if n > 0 && !measured(step.finalize) {
            out.push(format!("{who}'s finalizer (which takes no gas setting: profile it)"));
        }
        if self.edges[n].join_at_most.is_some() {
            if !step.calls.iter().any(|&g| g > 0) && !self.edges[n].join_call.is_set() {
                out.push(format!("the calls {who} joins"));
            }
        } else {
            for (i, call) in self.edges[n].calls.iter().enumerate() {
                if !measured(step.calls.get(i).copied()) && !call.is_set() {
                    out.push(format!("call {i} that {who} resumes from"));
                }
            }
        }
        if panics {
            return out;
        }
        let detached: Vec<&CallGas> = region.segments.iter().flat_map(|&g| &self.edges[g].detached).collect();
        for (i, call) in detached.iter().enumerate() {
            if !measured(step.detached.get(i).copied()) && !call.is_set() {
                out.push(format!("{who}'s detached call {i}"));
            }
        }
        let forwards: Vec<&CallGas> = region.segments.iter().flat_map(|&g| &self.edges[g].forwards).collect();
        if !forwards.is_empty() && !measured(step.forward) && !forwards.iter().all(|c| c.is_set()) {
            out.push(format!("{who}'s forwarded call"));
        }
        out
    }

    fn iteration(&mut self, l: usize) -> G {
        if !self.iterations.contains_key(&l) {
            let head = self.loops[l].head as usize;
            let region = self.region(head, head, Mode::Iteration(l), true);
            // The receipt that jumped to the head measured its code; settings
            // there are counted on top.
            let hints: Vec<Expr> =
                region.segments.iter().flat_map(|&g| self.edges[g].hints.clone()).collect();
            let overrides: Vec<Expr> =
                region.segments.iter().flat_map(|&g| self.edges[g].overrides.clone()).collect();
            let (rest, _, _) = self.region_cost(None, &region, Mode::Iteration(l));
            let cost = G::Sum(vec![G::floor(None, hints, 0), G::Exact(overrides), rest]);
            let value = cost.eval(&self.numbers);
            self.numbers.loops.insert(l, value);
            self.iterations.insert(l, cost);
        }
        G::Loop(l)
    }
}

/// `lock` is the flow's lockfile entry: `None` with no lockfile (or manual
/// gas), `Some(None)` with a lockfile that has no entry for the flow.
pub fn plan(flow: &str, edges: &[Edges], loops: &[LoopInfo], lock: Option<Option<&FlowGas>>) -> Plan {
    let len = edges.len();
    let mut resumed = vec![false; len];
    for e in edges {
        for &a in &e.awaits {
            resumed[a as usize] = true;
        }
    }
    let mut planner = Planner {
        edges,
        loops,
        lock,
        layouts: (0..len).map(|n| layout_hash(flow, n, edges)).collect(),
        head_of: loops.iter().enumerate().map(|(l, info)| (info.head as usize, l)).collect(),
        receipts: BTreeMap::new(),
        iterations: BTreeMap::new(),
        numbers: Numbers::default(),
        steps: vec![StepPlan::default(); len],
        override_checks: Vec::new(),
    };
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
    let unset_calls = edges
        .iter()
        .flat_map(|e| e.detached.iter().chain(&e.forwards).chain(&e.calls))
        .filter(|g| !g.is_set())
        .count();
    Plan {
        steps: planner.steps,
        receipts: planner.receipts,
        loops: planner.iterations,
        numbers: planner.numbers,
        gaps,
        stale,
        override_checks: planner.override_checks,
        unset_calls,
    }
}

/// The sum of gas settings, in gas units, saturating: a const overflow is a
/// hard error, not a plan.
pub fn gas_sum(v: &[Expr]) -> TokenStream {
    quote!(0u64 #(.saturating_add(::near_flow::__private::near_sdk::Gas::as_gas(#v)))*)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edges(awaits: &[u16], joins: &[u16], forwards: usize) -> Edges {
        Edges {
            awaits: awaits.to_vec(),
            joins: joins.to_vec(),
            forwards: vec![CallGas::default(); forwards],
            code: format!("{awaits:?}{joins:?}"),
            ..Default::default()
        }
    }

    /// As lowering records it: one call awaited into each resumed segment.
    fn graph(mut g: Vec<Edges>) -> Vec<Edges> {
        let targets: Vec<u16> = g.iter().flat_map(|e| e.awaits.clone()).collect();
        for a in targets {
            g[a as usize].calls = vec![CallGas::default()];
        }
        g
    }

    fn lock_step(edges: &[Edges], n: usize, step: StepGas) -> (String, StepGas) {
        let layout = layout_hex(layout_hash("f", n, edges));
        (n.to_string(), StepGas { layout: Some(layout), ..step })
    }

    const REJECT: u64 = REJECT_GAS + RECEIPT_GAS;
    /// `__flow_note`, which any flow may create as it ends.
    const NOTE: u64 = NOTE_GAS + 2 * RECEIPT_GAS;
    /// An `.await` of one unprofiled call: its call, resume receipt and
    /// finalizer are created, and the resume step runs.
    const AWAIT: u64 = RESUME_GAS + FINALIZE_GAS + 3 * RECEIPT_GAS;

    #[test]
    fn defaults_take_the_most_expensive_path() {
        // 0 awaits into 1 or 2 (branches); 1 awaits again into 3.
        let g =
            graph(vec![edges(&[1, 2], &[], 0), edges(&[3], &[], 0), edges(&[], &[], 0), edges(&[], &[], 0)]);
        let p = plan("f", &g, &[], None);
        assert_eq!(p.min_budget(), ENTRY_GAS + 2 * AWAIT + NOTE + REJECT);
        assert!(p.gaps.is_empty() && p.stale.is_empty(), "{:?}", p.gaps);
    }

    #[test]
    fn joins_and_forwards_count_in_their_receipt() {
        // 0 awaits into 1; 1 jumps to join 2, which forwards.
        let g = graph(vec![edges(&[1], &[], 0), edges(&[], &[2], 0), edges(&[], &[], 1)]);
        let p = plan("f", &g, &[], None);
        assert_eq!(p.min_budget(), ENTRY_GAS + AWAIT + WRAP_GAS + 2 * RECEIPT_GAS + NOTE + REJECT);
        assert_eq!(p.receipts.len(), 2, "the join starts no receipt");
        assert_eq!(p.unset_calls, 2, "neither the awaited nor the forwarded call has a gas setting");
    }

    #[test]
    fn lockfile_bounds_replace_defaults_and_prebuilt_calls_reserve_shares() {
        let g = graph(vec![edges(&[1], &[], 0), edges(&[], &[], 0)]);
        let mut flow = FlowGas::default();
        flow.steps.extend([
            lock_step(&g, 0, StepGas { receipt: Some(2 * TGAS), detached: vec![TGAS], ..Default::default() }),
            lock_step(
                &g,
                1,
                StepGas {
                    receipt: Some(TGAS),
                    finalize: Some(TGAS),
                    calls: vec![4 * TGAS, 3 * TGAS],
                    prebuilt: vec![1],
                    ..Default::default()
                },
            ),
        ]);
        let p = plan("f", &g, &[], Some(Some(&flow)));
        // Entry + detached + own call + resume + finalizer + 3 shares (2 calls,
        // 1 detached) of the prebuilt call + reject, and the fees of the 5
        // receipts the entry creates.
        let expected =
            2 * TGAS + TGAS + 4 * TGAS + TGAS + TGAS + 3 * (3 * TGAS) + NOTE + REJECT + 5 * RECEIPT_GAS;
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
        let p = plan("f", &g, &[], Some(Some(&flow)));
        assert_eq!(p.gaps, vec!["the entry (never profiled)".to_owned()]);
        assert_eq!(p.stale, vec![1]);
        assert_eq!(p.min_budget(), plan("f", &g, &[], None).min_budget(), "stale bounds are ignored");
    }

    #[test]
    fn every_unmeasured_receipt_and_call_is_a_gap_unless_a_setting_stands_in() {
        let mut g = graph(vec![edges(&[1], &[], 0), edges(&[], &[], 1)]);
        g[0].detached = vec![CallGas::default()];
        let mut flow = FlowGas::default();
        flow.steps.extend([
            lock_step(&g, 0, StepGas { receipt: Some(TGAS), ..Default::default() }),
            lock_step(&g, 1, StepGas { receipt: Some(TGAS), ..Default::default() }),
        ]);
        let p = plan("f", &g, &[], Some(Some(&flow)));
        assert_eq!(
            p.gaps,
            [
                "the entry's detached call 0",
                "step 1's finalizer (which takes no gas setting: profile it)",
                "call 0 that step 1 resumes from",
                "step 1's forwarded call",
            ]
        );
        g[0].detached[0].hint = Some(syn::parse_quote!(Gas::from_tgas(1)));
        g[1].calls[0].exact = Some(syn::parse_quote!(Gas::from_tgas(1)));
        let p = plan("f", &g, &[], Some(Some(&flow)));
        assert_eq!(
            p.gaps,
            ["step 1's finalizer (which takes no gas setting: profile it)", "step 1's forwarded call"]
        );
        // near-sdk's `.gas(..)` is reserved, so it stands in too.
        g[1].forwards[0].fixed = Some(syn::parse_quote!(Gas::from_tgas(25)));
        let p = plan("f", &g, &[], Some(Some(&flow)));
        assert_eq!(p.gaps, ["step 1's finalizer (which takes no gas setting: profile it)"]);
    }

    #[test]
    fn overrides_of_measured_items_are_checked() {
        let mut g = graph(vec![edges(&[1], &[], 0), edges(&[], &[], 1)]);
        g[1].calls[0].exact = Some(syn::parse_quote!(Gas::from_tgas(MAX / 2)));
        g[1].forwards[0].exact = Some(syn::parse_quote!(Gas::from_tgas(1)));
        let mut flow = FlowGas::default();
        flow.steps.extend([
            lock_step(&g, 0, StepGas { receipt: Some(TGAS), ..Default::default() }),
            lock_step(
                &g,
                1,
                StepGas {
                    receipt: Some(TGAS),
                    finalize: Some(TGAS),
                    calls: vec![5 * TGAS],
                    forward: Some(3 * TGAS),
                    ..Default::default()
                },
            ),
        ]);
        let p = plan("f", &g, &[], Some(Some(&flow)));
        // Constant expressions too: the compiler compares them.
        let mut checks: Vec<(&str, u64)> =
            p.override_checks.iter().map(|c| (c.what.as_str(), c.measured)).collect();
        checks.sort();
        assert_eq!(
            checks,
            [("call 0 that step 1 resumes from", 5 * TGAS), ("step 1's forwarded call", 3 * TGAS)]
        );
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
        let p = plan("f", &g, &[], Some(Some(&flow)));
        assert_eq!(
            p.gaps,
            [
                "step 1's finalizer (which takes no gas setting: profile it)",
                "call 0 that step 1 resumes from"
            ]
        );
    }

    #[test]
    fn a_join_takes_the_settings_of_the_call_it_joins() {
        let mut g = graph(vec![edges(&[1], &[], 0), edges(&[], &[], 0)]);
        g[1].calls.clear();
        g[1].join_at_most = Some(Count::Lit(3));
        g[1].join_call.hint = Some(syn::parse_quote!(Gas::from_tgas(4)));
        let p = plan("f", &g, &[], Some(Some(&FlowGas::default())));
        assert!(!p.gaps.iter().any(|gap| gap.contains("joins")), "{:?}", p.gaps);
        let consts = p.cost_consts(&Names { prefix: "F_" }).to_string();
        assert!(consts.contains("Gas :: from_tgas (4)"), "{consts}");
    }

    #[test]
    fn settings_render_as_floors_and_overrides() {
        let mut g = vec![edges(&[1], &[], 0), edges(&[], &[], 0)];
        g[0].hints.push(syn::parse_quote!(Gas::from_tgas(50)));
        g[1].overrides.push(syn::parse_quote!(Gas::from_tgas(2)));
        g[1].calls.push(CallGas { exact: Some(syn::parse_quote!(Gas::from_tgas(7))), ..Default::default() });
        let p = plan("f", &g, &[], None);
        assert_eq!(p.unset_calls, 0);
        // Settings count as zero here: the entry, step 1 and the call are set.
        assert_eq!(p.min_budget(), FINALIZE_GAS + 3 * RECEIPT_GAS + NOTE + REJECT);
        let consts = p.cost_consts(&Names { prefix: "F_" }).to_string();
        assert!(consts.contains("gas_floor"), "{consts}");
        assert!(consts.contains("Gas :: from_tgas (50)"), "{consts}");
        assert!(consts.contains("Gas :: as_gas (Gas :: from_tgas (7))"), "{consts}");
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
        let p = plan("f", &g, &loops, None);
        assert_eq!(p.min_budget(), ENTRY_GAS + 10 * AWAIT + NOTE + REJECT);
        // Inside the loop, a step reserves the rest of the flow with no more
        // iterations (here, the trace note at its end); each remaining
        // iteration adds one iteration's cost.
        let consts = p.cost_consts(&Names { prefix: "F_" }).to_string();
        assert!(consts.contains("const F_STEP2"), "{consts}");
        assert!(consts.contains("const F_LOOP0"), "{consts}");
        assert_eq!(p.numbers.receipts[&(Mode::Flow, 2)], RESUME_GAS + NOTE);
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
        let p = plan("f", &g, &loops, None);
        assert_eq!(p.min_budget(), ENTRY_GAS + 3 * 4 * AWAIT + NOTE + REJECT);
    }
}
