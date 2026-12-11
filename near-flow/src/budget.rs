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
//! Everything is charged at its bound: the parameters too, which a wasm
//! entry charges at their length, and the arguments of the calls the
//! entry's own receipt makes (the entry checks those again at what they
//! send). So a native budget can be larger than the one on chain.

use std::cell::RefCell;

pub use format::{Budget, Line, OUT_ENV};

/// The format `cargo near-flow budget` reads (`near_flow_profile::budget`).
mod format {
    near_flow_macros::budget_format!();
}

use crate::__private::bound::Size;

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
    /// decoding them is labelled with their bound.
    pub params: usize,
}

struct Eval<'a> {
    plan: &'a Plan,
    sizes: &'a [Size],
    values: Vec<u64>,
    /// The parameters' bound, for their term's label.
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
/// included.
#[doc(hidden)]
pub fn record(package: &str, flow: &str, plan: Plan, sizes: &[Size], entry_cost: u64, required: u64) {
    let budget = breakdown(package, flow, plan, sizes, entry_cost, required);
    if let Some(path) = std::env::var_os(OUT_ENV) {
        append(std::path::Path::new(&path), &budget)
            .unwrap_or_else(|e| panic!("near-flow: writing to {OUT_ENV} ({}): {e}", path.to_string_lossy()));
    }
    LAST.with(|l| *l.borrow_mut() = Some(budget));
}

/// Appends `budget` to the file at `path`, as a line of JSON. Tests run on
/// parallel threads, and in parallel processes: each line is written whole,
/// one writer at a time.
fn append(path: &std::path::Path, budget: &Budget) -> std::io::Result<()> {
    use std::io::Write;
    let mut line = serde_json::to_string(budget).expect("a budget serializes");
    line.push('\n');
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    file.lock()?;
    file.write_all(line.as_bytes())
}

/// The breakdown [`record`] records.
fn breakdown(
    package: &str,
    flow: &str,
    plan: Plan,
    sizes: &[Size],
    entry_cost: u64,
    required: u64,
) -> Budget {
    let params_charged = format!("at their bound of {} bytes", sizes[plan.params].len);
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
    Budget { package: package.to_owned(), flow: flow.to_owned(), total: required, lines }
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
        let budget = breakdown("pkg", "f", plan, &[size(0, 0), size(0, 4)], 23, 24);

        // As `cargo near-flow budget` reads it: one line of JSON each.
        let path = std::env::temp_dir().join(format!("near-flow-budget-test-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&path);
        append(&path, &budget).unwrap();
        append(&path, &budget).unwrap();
        let read: Vec<Budget> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(read, [budget.clone(), budget.clone()]);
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
