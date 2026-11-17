//! Gas reservations and the upfront budget, from the step graph and
//! `flow-gas.lock`.

use near_flow_profile::FlowGas;

use crate::lower::Edges;

const TGAS: u64 = 1_000_000_000_000;

// Mirrors `near_flow::config`; keep them in sync.
const ENTRY_GAS: u64 = 10 * TGAS;
const RESUME_GAS: u64 = 10 * TGAS;
const FINALIZE_GAS: u64 = 8 * TGAS;
const WRAP_GAS: u64 = 3 * TGAS;
const REJECT_GAS: u64 = 3 * TGAS;

/// The protocol's `max_total_prepaid_gas` (1 PGas since protocol version 83).
pub const MAX_PREPAID_GAS: u64 = 1000 * TGAS;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StepPlan {
    pub resume: u64,
    pub finalize: u64,
    pub calls: Vec<u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    /// Prepaid gas the most expensive path needs.
    pub budget: u64,
    /// Per segment; only segments that start a receipt after an `.await` have
    /// a nonzero `resume`.
    pub steps: Vec<StepPlan>,
    /// Receipts with no lockfile bound (`None` when there is no lockfile).
    pub unprofiled: Option<Vec<String>>,
}

pub fn tgas(gas: u64) -> String {
    format!("{:.1} Tgas", gas as f64 / TGAS as f64)
}

/// `lock` is the flow's lockfile entry: `None` with no lockfile, `Some(None)`
/// with a lockfile that has no entry for the flow.
pub fn plan(edges: &[Edges], lock: Option<Option<&FlowGas>>) -> Plan {
    let flow = lock.flatten();
    let step = |n: u16| flow.and_then(|f| f.steps.get(&n.to_string()));
    let mut unprofiled = Vec::new();

    let entry = flow.and_then(|f| f.entry);
    if entry.is_none() {
        unprofiled.push("the entry".to_owned());
    }
    let burn = |n: u16| match n {
        0 => entry.unwrap_or(ENTRY_GAS),
        n => step(n).and_then(|s| s.resume).unwrap_or(RESUME_GAS),
    };
    let finalize = |n: u16| step(n).and_then(|s| s.finalize).unwrap_or(FINALIZE_GAS);
    let calls = |n: u16| step(n).map(|s| s.calls.clone()).unwrap_or_default();
    let forward = |n: u16| match n {
        // Step 0 forwards directly: no `__flow_wrap`, and nothing measured.
        0 => 0,
        n => step(n).and_then(|s| s.forward).unwrap_or(0) + WRAP_GAS,
    };

    // Segments are numbered so that every successor comes after its
    // predecessor: compute costs from the last segment back.
    let mut cost = vec![0u64; edges.len()];
    let mut steps = vec![StepPlan::default(); edges.len()];
    let mut missing_steps = Vec::new();
    let mut resumed = vec![false; edges.len()];
    for e in edges {
        for &a in &e.awaits {
            resumed[a as usize] = true;
        }
    }
    for n in (0..edges.len()).rev() {
        let n16 = n as u16;
        let mut awaits = Vec::new();
        let mut forwards = false;
        let mut stack = vec![n];
        while let Some(s) = stack.pop() {
            awaits.extend(edges[s].awaits.iter().copied());
            forwards |= edges[s].forwards;
            stack.extend(edges[s].joins.iter().map(|&j| j as usize));
        }
        let outermost = n == 0;
        let after_await = awaits
            .iter()
            .map(|&a| {
                let reject = if outermost { REJECT_GAS } else { 0 };
                calls(a).iter().sum::<u64>() + cost[a as usize] + finalize(a) + reject
            })
            .max()
            .unwrap_or(0);
        let after = after_await.max(if forwards { forward(n16) } else { 0 });
        if n == 0 || resumed[n] {
            cost[n] = burn(n16) + after;
            if resumed[n] {
                steps[n] = StepPlan { resume: cost[n], finalize: finalize(n16), calls: calls(n16) };
                let s = step(n16);
                if s.and_then(|s| s.resume).is_none() || s.and_then(|s| s.finalize).is_none() {
                    missing_steps.push(n);
                }
            }
        } else {
            // A join runs in its predecessor's receipt.
            cost[n] = after;
        }
    }
    unprofiled.extend(missing_steps.iter().rev().map(|n| format!("step {n}")));
    Plan { budget: cost[0], steps, unprofiled: lock.map(|_| unprofiled) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use near_flow_profile::StepGas;

    fn edges(awaits: &[u16], joins: &[u16], forwards: bool) -> Edges {
        Edges { awaits: awaits.to_vec(), joins: joins.to_vec(), forwards }
    }

    #[test]
    fn defaults_take_the_most_expensive_path() {
        // 0 awaits into 1 or 2 (branches); 1 awaits again into 3.
        let g = vec![
            edges(&[1, 2], &[], false),
            edges(&[3], &[], false),
            edges(&[], &[], false),
            edges(&[], &[], false),
        ];
        let p = plan(&g, None);
        let step3 = RESUME_GAS;
        let step1 = RESUME_GAS + step3 + FINALIZE_GAS;
        assert_eq!(p.steps[3].resume, step3);
        assert_eq!(p.steps[1].resume, step1);
        assert_eq!(p.budget, ENTRY_GAS + step1 + FINALIZE_GAS + REJECT_GAS);
        assert_eq!(p.unprofiled, None);
    }

    #[test]
    fn joins_and_forwards_count_in_their_receipt() {
        // 0 awaits into 1; 1 jumps to join 2, which forwards.
        let g = vec![edges(&[1], &[], false), edges(&[], &[2], false), edges(&[], &[], true)];
        let p = plan(&g, None);
        assert_eq!(p.steps[2], StepPlan::default());
        assert_eq!(p.steps[1].resume, RESUME_GAS + WRAP_GAS);
    }

    #[test]
    fn lockfile_bounds_replace_defaults() {
        let mut flow = FlowGas { entry: Some(2 * TGAS), ..Default::default() };
        flow.steps.insert(
            "1".into(),
            StepGas { resume: Some(TGAS), finalize: Some(TGAS), calls: vec![4 * TGAS, TGAS], forward: None },
        );
        let g = vec![edges(&[1], &[], false), edges(&[], &[], false)];
        let p = plan(&g, Some(Some(&flow)));
        assert_eq!(p.steps[1], StepPlan { resume: TGAS, finalize: TGAS, calls: vec![4 * TGAS, TGAS] });
        assert_eq!(p.budget, 2 * TGAS + 5 * TGAS + TGAS + TGAS + REJECT_GAS);
        assert_eq!(p.unprofiled, Some(vec![]));

        let p = plan(&g, Some(None));
        assert_eq!(p.unprofiled, Some(vec!["the entry".to_owned(), "step 1".to_owned()]));
    }
}
