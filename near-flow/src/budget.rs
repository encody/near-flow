//! What a flow's budget is made of, in native builds (unit tests and
//! [`FlowTester`](crate::FlowTester)).
//!
//! The macro plans each flow's budget as a tree of costs: every receipt on a
//! path, its finalizer, the calls it makes and the fees for creating them,
//! and the sizes it charges at their bounds. In native builds the entry also
//! keeps that tree, labelled, and evaluates it with the sizes it has just
//! computed, the same ones its budget check uses: a [`Budget`]. Where the
//! flow can continue in several ways, the breakdown follows the most
//! expensive one, as the budget does.
//!
//! [`FlowRun::budget`](crate::FlowRun::budget) gives the breakdown of the
//! run's entry. With [`OUT_ENV`] set, every entry also appends its
//! breakdown to that file, which `cargo near-flow budget` reads.
//!
//! The parameters are charged at their length, as the entry charges them;
//! everything else at its bound, the arguments of the calls the entry's own
//! receipt makes included (the entry checks those again at what they send).

use std::cell::RefCell;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::__private::bound::Size;
use crate::config::costs::fees::TGAS;

/// Set to a file's path, every flow entry run natively appends its
/// [`Budget`] to it, as a line of JSON.
pub const OUT_ENV: &str = "NEAR_FLOW_BUDGET";

/// A flow's budget as one entry planned it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Budget {
    /// The contract's package.
    pub package: String,
    pub flow: String,
    /// The prepaid gas the flow needs: the sum of [`Budget::lines`] at
    /// depth 0, or its `min_prepaid_gas` if that is more.
    pub total: u64,
    /// The terms, in order; each line's terms follow it, one level deeper.
    pub lines: Vec<Line>,
}

/// One term of a [`Budget`], in gas.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Line {
    pub depth: usize,
    pub label: String,
    pub gas: u64,
}

impl fmt::Display for Budget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "flow `{}` ({}): {} of prepaid gas", self.flow, self.package, tgas(self.total))?;
        let width = self.lines.iter().map(|l| 2 * l.depth + l.label.chars().count()).max().unwrap_or(0);
        for l in &self.lines {
            let indent = "  ".repeat(l.depth + 1);
            let pad = width - 2 * l.depth;
            writeln!(f, "{indent}{:<pad$}  {:>12}", l.label, tgas(l.gas))?;
        }
        Ok(())
    }
}

/// `gas` in Tgas, to the thousandth.
fn tgas(gas: u64) -> String {
    let thousandths = (gas + TGAS / 2000) / (TGAS / 1000);
    format!("{}.{:03} Tgas", thousandths / 1000, thousandths % 1000)
}

thread_local! {
    static LAST: RefCell<Option<Budget>> = const { RefCell::new(None) };
}

/// The breakdown the last flow entry on this thread recorded, taken.
pub(crate) fn take_last() -> Option<Budget> {
    LAST.with(|l| l.borrow_mut().take())
}

/// A labelled cost tree, as the macro plans it.
#[doc(hidden)]
pub enum Node {
    Lit(u64),
    Sum(Vec<Node>),
    Max(Vec<Node>),
    Times(u64, Box<Node>),
    /// Another tree in [`Plan::nodes`]: a receipt's cost, or a loop
    /// iteration's.
    Ref(usize),
    /// What entry `n` of the sizes table costs the receipt sending it, and
    /// the one receiving it.
    Send(usize),
    Recv(usize),
    /// A term, shown with its value only.
    Term(&'static str, Box<Node>),
    /// A part, shown with its value and then its terms.
    Group(&'static str, Box<Node>),
}

/// A flow's cost trees: each refers only to those before it.
#[doc(hidden)]
pub struct Plan {
    pub nodes: Vec<Node>,
    /// The entry receipt's tree.
    pub entry: usize,
    /// `__flow_reject`, which the outermost finalizer may create.
    pub reject: u64,
    /// Where the flow's parameters are in the sizes table: the term
    /// decoding them is labelled with how they were charged.
    pub params: usize,
}

struct Eval<'a> {
    plan: &'a Plan,
    sizes: &'a [Size],
    values: Vec<u64>,
    /// How the parameters were charged, for their term's label.
    params_charged: String,
}

impl Eval<'_> {
    fn value(&self, node: &Node) -> u64 {
        match node {
            Node::Lit(v) => *v,
            Node::Sum(v) => v.iter().fold(0u64, |a, n| a.saturating_add(self.value(n))),
            Node::Max(v) => v.iter().map(|n| self.value(n)).max().unwrap_or(0),
            Node::Times(c, n) => c.saturating_mul(self.value(n)),
            Node::Ref(i) => self.values[*i],
            Node::Send(i) => self.sizes[*i].send,
            Node::Recv(i) => self.sizes[*i].recv,
            Node::Term(_, n) | Node::Group(_, n) => self.value(n),
        }
    }

    /// `node`'s lines, following the most expensive way on at each choice.
    fn lines(&self, node: &Node, depth: usize, out: &mut Vec<Line>) {
        match node {
            Node::Sum(v) => v.iter().for_each(|n| self.lines(n, depth, out)),
            // The first of the most expensive, as the budget takes it
            // (`max_by_key` keeps the last of equals).
            Node::Max(v) => {
                if let Some(n) = v.iter().rev().max_by_key(|n| self.value(n)) {
                    self.lines(n, depth, out);
                }
            }
            Node::Times(_, n) => self.lines(n, depth, out),
            Node::Ref(i) => self.lines(&self.plan.nodes[*i], depth, out),
            Node::Term(label, n) => {
                let gas = self.value(n);
                if matches!(**n, Node::Recv(i) if i == self.plan.params) {
                    self.line(depth, &format!("{label}, {}", self.params_charged), gas, out);
                } else {
                    self.line(depth, label, gas, out);
                }
            }
            Node::Group(label, n) => {
                if self.line(depth, label, self.value(n), out) {
                    self.lines(n, depth + 1, out);
                }
            }
            // Every term the planner charges is labelled.
            Node::Lit(_) | Node::Send(_) | Node::Recv(_) => assert_eq!(
                self.value(node),
                0,
                "near-flow: an unlabelled term in a budget breakdown: a bug in near-flow"
            ),
        }
    }

    /// Adds a line unless it costs nothing; whether it did.
    fn line(&self, depth: usize, label: &str, gas: u64, out: &mut Vec<Line>) -> bool {
        let shown = gas > 0;
        if shown {
            out.push(Line { depth, label: label.to_owned(), gas });
        }
        shown
    }
}

/// Records the entry's breakdown at `sizes`. `entry_cost` is the entry
/// receipt's cost as the generated costs function computed it, and
/// `required` the prepaid gas its check asks for, `min_prepaid_gas`
/// included. `params_at_length`: the entry charged its parameters at their
/// length (as a wasm build does), not at their bound (as when a native test
/// calls the method directly).
#[doc(hidden)]
pub fn record(
    package: &str,
    flow: &str,
    plan: Plan,
    sizes: &[Size],
    entry_cost: u64,
    required: u64,
    params_at_length: bool,
) {
    let len = sizes[plan.params].len;
    let params_charged = if params_at_length {
        format!("at their {len} bytes")
    } else {
        format!("at their bound of {len} bytes")
    };
    let mut eval = Eval { plan: &plan, sizes, values: Vec::with_capacity(plan.nodes.len()), params_charged };
    for node in &plan.nodes {
        let value = eval.value(node);
        eval.values.push(value);
    }
    assert_eq!(
        eval.values[plan.entry], entry_cost,
        "near-flow: the budget breakdown of `{flow}` disagrees with its budget: a bug in near-flow"
    );
    let mut lines = Vec::new();
    eval.lines(&plan.nodes[plan.entry], 0, &mut lines);
    eval.line(0, "`__flow_reject`, if the flow fails", plan.reject, &mut lines);
    let budget = Budget { package: package.to_owned(), flow: flow.to_owned(), total: required, lines };
    if let Some(path) = std::env::var_os(OUT_ENV) {
        use std::io::Write;
        let line = serde_json::to_string(&budget).expect("a budget serializes");
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut f| writeln!(f, "{line}"))
            .unwrap_or_else(|e| panic!("near-flow: writing to {OUT_ENV} ({}): {e}", path.to_string_lossy()));
    }
    LAST.with(|l| *l.borrow_mut() = Some(budget));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(send: u64, recv: u64) -> Size {
        Size { len: 0, send, recv }
    }

    #[test]
    fn the_breakdown_follows_the_most_expensive_way_on() {
        // An iteration (node 0), run twice by the entry (node 1), which then
        // either ends (3) or awaits (5).
        let plan = Plan {
            nodes: vec![
                Node::Group("each iteration", Box::new(Node::Term("a call", Box::new(Node::Lit(2))))),
                Node::Group(
                    "the entry receipt",
                    Box::new(Node::Sum(vec![
                        Node::Term("its code", Box::new(Node::Lit(10))),
                        Node::Term("decoding the parameters", Box::new(Node::Recv(1))),
                        Node::Group("a loop", Box::new(Node::Times(2, Box::new(Node::Ref(0))))),
                        Node::Max(vec![
                            Node::Group("ending", Box::new(Node::Term("note", Box::new(Node::Lit(3))))),
                            Node::Group("awaiting", Box::new(Node::Term("a call", Box::new(Node::Lit(5))))),
                        ]),
                    ])),
                ),
            ],
            entry: 1,
            reject: 1,
            params: 1,
        };
        record("pkg", "f", plan, &[size(0, 0), size(0, 4)], 23, 24, false);
        let budget = take_last().unwrap();
        let shown: Vec<(usize, &str, u64)> =
            budget.lines.iter().map(|l| (l.depth, l.label.as_str(), l.gas)).collect();
        assert_eq!(
            shown,
            [
                (0, "the entry receipt", 23),
                (1, "its code", 10),
                (1, "decoding the parameters, at their bound of 0 bytes", 4),
                (1, "a loop", 4),
                (2, "each iteration", 2),
                (3, "a call", 2),
                (1, "awaiting", 5),
                (2, "a call", 5),
                (0, "`__flow_reject`, if the flow fails", 1),
            ]
        );
        assert_eq!(budget.total, 24);
        assert!(budget.to_string().starts_with("flow `f` (pkg): 0.000 Tgas of prepaid gas\n"));
    }
}
