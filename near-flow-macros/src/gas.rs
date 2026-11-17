//! Gas reservations and the upfront budget, from the step graph,
//! `flow-gas.lock` and the gas settings written in the flow.
//!
//! Gas settings are constant expressions only the compiler can evaluate, so
//! costs are built as [`G`] trees: rendered into `const` items for the
//! generated code, and evaluated here (settings as zero) for compile-time
//! checks and messages.

use near_flow_profile::{layout_hex, FlowGas};
use proc_macro2::{Ident, TokenStream};
use quote::quote;
use syn::Expr;

use crate::hints::CallGas;
use crate::lower::Edges;

const TGAS: u64 = 1_000_000_000_000;

// Mirrors `near_flow::config`; keep them in sync.
const ENTRY_GAS: u64 = 10 * TGAS;
const RESUME_GAS: u64 = 10 * TGAS;
const FINALIZE_GAS: u64 = 8 * TGAS;
const WRAP_GAS: u64 = 3 * TGAS;
const REJECT_GAS: u64 = 3 * TGAS;
const RECEIPT_GAS: u64 = TGAS;

/// The protocol's `max_total_prepaid_gas` (1 PGas since protocol version 83).
pub const MAX_PREPAID_GAS: u64 = 1000 * TGAS;

pub fn tgas(gas: u64) -> String {
    format!("{:.1} Tgas", gas as f64 / TGAS as f64)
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
    Times(u64, Box<G>),
    /// The cost of the receipt starting at this segment.
    Step(u16),
}

impl G {
    fn floor(profiled: Option<u64>, hints: impl IntoIterator<Item = Expr>, default: u64) -> G {
        G::Floor { profiled, hints: hints.into_iter().collect(), default }
    }

    fn call(profiled: Option<u64>, gas: &CallGas) -> G {
        match &gas.exact {
            Some(e) => G::Exact(vec![e.clone()]),
            None => G::floor(profiled, gas.hint.clone(), 0),
        }
    }

    /// With every gas setting as zero: a lower bound of the compiled value.
    fn eval(&self, steps: &[u64]) -> u64 {
        match self {
            G::Lit(n) => *n,
            G::Floor { profiled, hints, default } => {
                profiled.unwrap_or(if hints.is_empty() { *default } else { 0 })
            }
            G::Exact(_) => 0,
            G::Sum(v) => v.iter().fold(0u64, |a, g| a.saturating_add(g.eval(steps))),
            G::Max(v) => v.iter().map(|g| g.eval(steps)).max().unwrap_or(0),
            G::Times(n, g) => n.saturating_mul(g.eval(steps)),
            G::Step(n) => steps[*n as usize],
        }
    }

    fn tokens(&self, step: &dyn Fn(u16) -> TokenStream) -> TokenStream {
        let p = quote!(::near_flow::__private);
        let gas_sum = |v: &[Expr]| quote!((0u64 #(+ #p::near_sdk::Gas::as_gas(#v))*));
        match self {
            G::Lit(n) => quote!(#n),
            G::Floor { profiled, hints, default } => {
                let profiled = match profiled {
                    Some(n) => quote!(::core::option::Option::Some(#n)),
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
            G::Sum(v) => {
                let v = v.iter().map(|g| g.tokens(step));
                quote!((0u64 #(+ #v)*))
            }
            G::Max(v) => v.iter().fold(quote!(0u64), |acc, g| {
                let g = g.tokens(step);
                quote!(#p::gas_max(#acc, #g))
            }),
            G::Times(n, g) => {
                let g = g.tokens(step);
                quote!((#n * #g))
            }
            G::Step(n) => step(*n),
        }
    }
}

#[derive(Clone)]
struct StepPlan {
    resume: G,
    finalize: G,
    calls: Vec<G>,
    detached: Vec<G>,
    forward: G,
    layout: u64,
    hint: G,
}

impl Default for StepPlan {
    fn default() -> Self {
        StepPlan {
            resume: G::Lit(0),
            finalize: G::Lit(0),
            calls: Vec::new(),
            detached: Vec::new(),
            forward: G::Lit(0),
            layout: 0,
            hint: G::Lit(0),
        }
    }
}

pub struct Plan {
    steps: Vec<StepPlan>,
    /// The receipt cost of each segment that starts a receipt.
    costs: Vec<(u16, G)>,
    /// The budget with every gas setting as zero.
    pub min_budget: u64,
    /// With a lockfile: receipts it has no bounds for.
    pub unprofiled: Vec<String>,
    /// Steps whose lockfile bounds are for different code.
    pub stale: Vec<u16>,
    /// Awaited, forwarded and detached calls with no `.gas_hint(..)` or
    /// `.gas_override(..)`.
    pub unset_calls: usize,
}

impl Plan {
    /// `const` items for each receipt's cost, named by `step_const`.
    pub fn cost_consts(&self, step_const: &dyn Fn(u16) -> Ident) -> TokenStream {
        let step = |n: u16| {
            let c = step_const(n);
            quote!(Self::#c)
        };
        self.costs
            .iter()
            .map(|(n, g)| {
                let c = step_const(*n);
                let g = g.tokens(&step);
                quote!(const #c: u64 = #g;)
            })
            .collect()
    }

    /// `StepGas` values, per segment.
    pub fn step_gas(&self, step_const: &dyn Fn(u16) -> Ident) -> Vec<TokenStream> {
        let step = |n: u16| {
            let c = step_const(n);
            quote!(Self::#c)
        };
        self.steps
            .iter()
            .map(|s| {
                let resume = s.resume.tokens(&step);
                let finalize = s.finalize.tokens(&step);
                let calls = s.calls.iter().map(|g| g.tokens(&step));
                let detached = s.detached.iter().map(|g| g.tokens(&step));
                let forward = s.forward.tokens(&step);
                let layout = s.layout;
                let hint = s.hint.tokens(&step);
                quote!(::near_flow::__private::StepGas {
                    resume: #resume,
                    finalize: #finalize,
                    calls: &[#(#calls),*],
                    detached: &[#(#detached),*],
                    forward: #forward,
                    layout: #layout,
                    hint: #hint,
                })
            })
            .collect()
    }
}

/// The segments a receipt starting at `n` runs: `n` and every join it
/// reaches.
fn region(n: usize, edges: &[Edges]) -> Vec<usize> {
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
    let code: Vec<&str> = region(n, edges).iter().map(|&s| edges[s].code.as_str()).collect();
    u64::from_le_bytes(crate::flows::fnv64(&format!("near-flow/{flow}/{n}/{}", code.join(" | "))))
}

/// `lock` is the flow's lockfile entry: `None` with no lockfile (or manual
/// gas), `Some(None)` with a lockfile that has no entry for the flow.
pub fn plan(flow: &str, edges: &[Edges], lock: Option<Option<&FlowGas>>) -> Plan {
    let len = edges.len();
    let mut resumed = vec![false; len];
    for e in edges {
        for &a in &e.awaits {
            resumed[a as usize] = true;
        }
    }
    let layouts: Vec<u64> = (0..len).map(|n| layout_hash(flow, n, edges)).collect();
    let locked = |n: usize| lock.flatten()?.steps.get(&n.to_string());
    let profiled =
        |n: usize| locked(n).filter(|s| s.layout.as_deref() == Some(layout_hex(layouts[n]).as_str()));

    let mut steps = vec![StepPlan::default(); len];
    let mut stale = Vec::new();
    let mut unprofiled = Vec::new();
    let mut costs = Vec::new();
    let mut numeric = vec![0u64; len];
    let mut unset_calls = 0;

    // Every successor has a higher number than its predecessor: compute
    // costs from the last segment back.
    for n in (0..len).rev() {
        if n != 0 && !resumed[n] {
            continue;
        }
        let here = profiled(n);
        if locked(n).is_some() && here.is_none() {
            stale.push(n as u16);
        } else if lock.is_some() && here.and_then(|s| s.receipt).is_none() {
            unprofiled.push(if n == 0 { "the entry".to_owned() } else { format!("step {n}") });
        }

        let region = region(n, edges);
        let all = |f: fn(&Edges) -> &[Expr]| -> Vec<Expr> {
            region.iter().flat_map(|&s| f(&edges[s]).to_vec()).collect()
        };
        let hints = all(|e| &e.hints);
        let overrides = all(|e| &e.overrides);
        let detached: Vec<CallGas> = region.iter().flat_map(|&s| edges[s].detached.clone()).collect();
        let forwards: Vec<CallGas> = region.iter().flat_map(|&s| edges[s].forwards.clone()).collect();
        let awaits: Vec<u16> = region.iter().flat_map(|&s| edges[s].awaits.clone()).collect();
        unset_calls += detached.iter().chain(&forwards).filter(|g| !g.is_set()).count();

        let default = if n == 0 { ENTRY_GAS } else { RESUME_GAS };
        let burn = if overrides.is_empty() {
            G::floor(here.and_then(|s| s.receipt), hints.clone(), default)
        } else {
            G::Exact(overrides)
        };
        let measured_detached = here.map(|s| s.detached.as_slice()).unwrap_or_default();
        let detached_count = measured_detached.len().max(detached.len());
        let detached_items: Vec<G> = (0..detached_count)
            .map(|i| {
                G::call(measured_detached.get(i).copied(), &detached.get(i).cloned().unwrap_or_default())
            })
            .collect();

        let mut options = Vec::new();
        for &a in &awaits {
            let a = a as usize;
            let there = profiled(a);
            let settings = &edges[a].calls;
            unset_calls += settings.iter().filter(|g| !g.is_set()).count();
            let count = there.map_or(0, |s| s.calls.len()).max(settings.len());
            let items: Vec<G> = (0..count)
                .map(|i| {
                    G::call(
                        there.and_then(|s| s.calls.get(i).copied()),
                        &settings.get(i).cloned().unwrap_or_default(),
                    )
                })
                .collect();
            let prebuilt = |i: usize| there.is_some_and(|s| s.prebuilt.contains(&i));
            let own: Vec<G> = (0..count).filter(|&i| !prebuilt(i)).map(|i| items[i].clone()).collect();
            let shared: Vec<G> = (0..count).filter(|&i| prebuilt(i)).map(|i| items[i].clone()).collect();
            let finalize = G::floor(there.and_then(|s| s.finalize), [], FINALIZE_GAS);
            // The calls, the resume receipt and its finalizer.
            let created = G::Lit((count as u64 + 2) * RECEIPT_GAS);
            let mut path = vec![G::Sum(own), G::Step(a as u16), finalize.clone(), created];
            if !shared.is_empty() {
                // Calls near-sdk built get only a weight share of the
                // receipt's unused gas, split evenly among its calls.
                path.push(G::Times((count + detached_count) as u64, Box::new(G::Sum(shared))));
            }
            if n == 0 {
                path.push(G::Lit(REJECT_GAS + RECEIPT_GAS));
            }
            options.push(G::Sum(path));
            steps[a].calls = items;
            steps[a].finalize = finalize;
        }

        let forward = forwards
            .iter()
            .map(|g| G::call(here.and_then(|s| s.forward), g))
            .reduce(|a, b| G::Max(vec![a, b]))
            .unwrap_or(G::Lit(0));
        if !forwards.is_empty() {
            let mut call = forward.clone();
            if here.is_some_and(|s| s.forward_prebuilt) {
                call = G::Times(1 + detached_count as u64, Box::new(call));
            }
            // Step 0 forwards directly; later steps through `__flow_wrap`.
            options.push(if n == 0 {
                G::Sum(vec![call, G::Lit(RECEIPT_GAS)])
            } else {
                G::Sum(vec![call, G::Lit(WRAP_GAS + 2 * RECEIPT_GAS)])
            });
        }

        let detached_fees = G::Lit(detached_count as u64 * RECEIPT_GAS);
        let cost = G::Sum(vec![burn, G::Sum(detached_items.clone()), detached_fees, G::Max(options)]);
        numeric[n] = cost.eval(&numeric);
        costs.push((n as u16, cost));
        let s = &mut steps[n];
        s.resume = if n == 0 { G::Lit(0) } else { G::Step(n as u16) };
        s.detached = detached_items;
        s.forward = forward;
        s.layout = layouts[n];
        s.hint = G::floor(None, hints, 0);
    }
    unprofiled.reverse();
    stale.reverse();
    Plan { steps, costs, min_budget: numeric[0], unprofiled, stale, unset_calls }
}

#[cfg(test)]
mod tests {
    use super::*;
    use near_flow_profile::StepGas;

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

    #[test]
    fn defaults_take_the_most_expensive_path() {
        // 0 awaits into 1 or 2 (branches); 1 awaits again into 3.
        let g =
            graph(vec![edges(&[1, 2], &[], 0), edges(&[3], &[], 0), edges(&[], &[], 0), edges(&[], &[], 0)]);
        let p = plan("f", &g, None);
        // Each await creates its call, a resume receipt and a finalizer.
        let step1 = RESUME_GAS + RESUME_GAS + FINALIZE_GAS + 3 * RECEIPT_GAS;
        assert_eq!(p.min_budget, ENTRY_GAS + step1 + FINALIZE_GAS + 3 * RECEIPT_GAS + REJECT);
        assert!(p.unprofiled.is_empty() && p.stale.is_empty());
    }

    #[test]
    fn joins_and_forwards_count_in_their_receipt() {
        // 0 awaits into 1; 1 jumps to join 2, which forwards.
        let g = graph(vec![edges(&[1], &[], 0), edges(&[], &[2], 0), edges(&[], &[], 1)]);
        let p = plan("f", &g, None);
        let step1 = RESUME_GAS + WRAP_GAS + 2 * RECEIPT_GAS;
        assert_eq!(p.min_budget, ENTRY_GAS + step1 + FINALIZE_GAS + 3 * RECEIPT_GAS + REJECT);
        assert_eq!(p.costs.len(), 2, "the join starts no receipt");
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
        let p = plan("f", &g, Some(Some(&flow)));
        // Entry + detached + own call + resume + finalizer + 3 shares (2 calls,
        // 1 detached) of the prebuilt call + reject, and the fees of the 5
        // receipts the entry creates.
        let expected = 2 * TGAS + TGAS + 4 * TGAS + TGAS + TGAS + 3 * (3 * TGAS) + REJECT + 5 * RECEIPT_GAS;
        assert_eq!(p.min_budget, expected);
        assert!(p.unprofiled.is_empty() && p.stale.is_empty());
    }

    #[test]
    fn stale_and_missing_steps_are_reported() {
        let g = graph(vec![edges(&[1], &[], 0), edges(&[], &[], 0)]);
        let mut flow = FlowGas::default();
        flow.steps.insert(
            "1".into(),
            StepGas { layout: Some("0".into()), receipt: Some(TGAS), ..Default::default() },
        );
        let p = plan("f", &g, Some(Some(&flow)));
        assert_eq!(p.unprofiled, vec!["the entry".to_owned()]);
        assert_eq!(p.stale, vec![1]);
        assert_eq!(p.min_budget, plan("f", &g, None).min_budget, "stale bounds are ignored");
    }

    #[test]
    fn settings_render_as_floors_and_overrides() {
        let mut g = vec![edges(&[1], &[], 0), edges(&[], &[], 0)];
        g[0].hints.push(syn::parse_quote!(Gas::from_tgas(50)));
        g[1].overrides.push(syn::parse_quote!(Gas::from_tgas(2)));
        g[1].calls.push(CallGas { hint: None, exact: Some(syn::parse_quote!(Gas::from_tgas(7))) });
        let p = plan("f", &g, None);
        assert_eq!(p.unset_calls, 0);
        // Settings count as zero here: the entry, step 1 and the call are set.
        assert_eq!(p.min_budget, FINALIZE_GAS + 3 * RECEIPT_GAS + REJECT);
        let consts = p.cost_consts(&|n| quote::format_ident!("S{n}")).to_string();
        assert!(consts.contains("gas_floor"), "{consts}");
        assert!(consts.contains("Gas :: from_tgas (50)"), "{consts}");
        assert!(consts.contains("Gas :: as_gas (Gas :: from_tgas (7))"), "{consts}");
    }
}
