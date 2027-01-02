//! Loops containing `.await`, and `join_all`.

// These contracts have no `flow-gas.lock`, so every flow warns of its gaps.
#![allow(deprecated)]

use near_flow::FlowTester;
use near_flow::prelude::*;
use near_sdk::serde_json::json;
use near_sdk::test_utils::VMContextBuilder;
use near_sdk::{AccountId, PanicOnDefault, near, testing_env};

#[near_flow::ext(ext_svc)]
pub trait Svc {
    fn get(&self, key: Key) -> u64;
}

/// Carried across `.await`s, so it needs a bound.
type Key = BoundedString<16>;

#[near(contract_state)]
#[derive(PanicOnDefault)]
pub struct Loops {
    log: Vec<String>,
    queue: Vec<Key>,
}

fn val(r: CallResult<u64>) -> u64 {
    r.ok().and_then(|r| r.ok()).unwrap_or(0)
}

#[near_flow::flow]
#[near]
impl Loops {
    /// A bound may be any constant expression, `Self`'s constants included.
    const FIRST: usize = 3;

    #[init]
    pub fn new() -> Self {
        Self { log: Vec::new(), queue: Vec::new() }
    }

    /// Reads each key in turn; keys starting with `skip` are skipped without
    /// an `.await`.
    pub async fn sum_all(&mut self, svc: AccountId, keys: Vec<Key>) -> u64 {
        let mut total = 0u64;
        #[max_iterations(3)]
        for key in keys {
            if key.starts_with("skip") {
                continue;
            }
            let v = val(ext_svc::ext_awaitable(svc.clone()).get(key.clone()).await);
            self.log.push(format!("{key}={v}"));
            total += v;
        }
        total
    }

    /// A body may bind a name whose outer local is dead in the loop: the
    /// outer `key` was moved before it, and nothing after the loop reads it.
    pub async fn rebinds(&mut self, svc: AccountId, key: Key) -> u64 {
        self.log.push(key.into_inner());
        let mut total = 0u64;
        #[max_iterations(2)]
        for n in 0..2u8 {
            let key: Key = format!("k{n}").try_into().unwrap();
            total += val(ext_svc::ext_awaitable(svc.clone()).get(key).await);
        }
        total
    }

    /// The same loop, logging its total afterwards.
    pub async fn first_three(&mut self, svc: AccountId, keys: Vec<Key>) -> u64 {
        let mut total = 0u64;
        #[max_iterations(Self::FIRST)]
        for key in keys {
            total += val(ext_svc::ext_awaitable(svc.clone()).get(key).await);
        }
        self.log.push(format!("total {total}"));
        total
    }

    /// Reads `n`, `n - 1`, .. until a read returns 0.
    pub async fn countdown(&mut self, svc: AccountId, mut n: u64) -> u64 {
        let mut reads = 0u64;
        #[max_iterations(Self::FIRST + 1)]
        while n > 0 {
            n = val(ext_svc::ext_awaitable(svc.clone()).get(Key::truncating(&format!("{n}"))).await);
            reads += 1;
        }
        reads
    }

    /// The first of the last five keys whose value is over 5.
    pub async fn find(&mut self, svc: AccountId, keys: BoundedVec<Key, 8>) -> Key {
        let mut keys = keys;
        let mut found = Key::new();
        #[max_iterations(5)]
        loop {
            let Some(key) = keys.pop() else { break };
            if val(ext_svc::ext_awaitable(svc.clone()).get(key.clone()).await) > 5 {
                found = key;
                break;
            }
        }
        found
    }

    /// `while let` over a stack.
    pub async fn drain_stack(&mut self, svc: AccountId, mut stack: BoundedVec<Key, 8>) -> u64 {
        let mut total = 0;
        #[max_iterations(3)]
        while let Some(key) = stack.pop() {
            total += val(ext_svc::ext_awaitable(svc.clone()).get(key).await);
        }
        total
    }

    /// Pops from stored state in the loop condition.
    pub async fn process_queue(&mut self, svc: AccountId) {
        #[max_iterations(2)]
        while let Some(key) = self.queue.pop() {
            let _ = ext_svc::ext_awaitable(svc.clone()).get(key.clone()).await;
            self.log.push(key.to_string());
        }
    }

    /// Nested loops, with a labeled `break` from the inner one.
    pub async fn grid(&mut self, svc: AccountId, rows: Vec<BoundedVec<Key, 2>>) -> u64 {
        let mut total = 0;
        #[max_iterations(2)]
        'rows: for row in rows {
            #[max_iterations(2)]
            for key in row {
                if &*key == "stop" {
                    break 'rows;
                }
                total += val(ext_svc::ext_awaitable(svc.clone()).get(key).await);
            }
        }
        total
    }

    /// All keys at once.
    pub async fn read_all(&mut self, svc: AccountId, keys: BoundedVec<Key, 3>) -> u64 {
        let results = join_all::<3, _>(keys.map(|k| ext_svc::ext_awaitable(svc.clone()).get(k))).await;
        results.into_iter().map(val).sum()
    }

    /// Debits before reading the first three keys, and refunds each read
    /// that reverted.
    pub async fn charge_and_read(&mut self, svc: AccountId, keys: Vec<Key>) -> usize {
        self.log.push("debit".to_owned());
        let first = BoundedVec::<Key, 3>::truncating(keys);
        let results = join_all::<3, _>(first.map(|k| ext_svc::ext_awaitable(svc.clone()).get(k))).await;
        for r in &results {
            if r.is_err() {
                self.log.push("refund".to_owned());
            }
        }
        results.len()
    }

    pub fn set_queue(&mut self, queue: Vec<Key>) {
        self.queue = queue;
    }

    pub fn queue(&self) -> Vec<String> {
        self.queue.iter().map(ToString::to_string).collect()
    }

    pub fn entries(&self) -> Vec<String> {
        self.log.clone()
    }
}

fn svc() -> AccountId {
    "svc.near".parse().unwrap()
}

fn keys(k: &[&str]) -> Vec<Key> {
    k.iter().map(|s| Key::try_from(*s).unwrap()).collect()
}

fn stack(k: &[&str]) -> BoundedVec<Key, 8> {
    BoundedVec::try_from(keys(k)).unwrap()
}

fn tester() -> FlowTester<Loops> {
    testing_env!(
        VMContextBuilder::new()
            .current_account_id("loops.near".parse().unwrap())
            .predecessor_account_id("user.near".parse().unwrap())
            .build()
    );
    FlowTester::new(Loops::new())
}

/// Resolves every pending call with `values` in turn, settling after each.
fn feed(t: &mut FlowTester<Loops>, run: &near_flow::FlowRun<Loops>, values: &[u64]) {
    for &v in values {
        assert!(run.is_pending(), "ran out of steps before {v}");
        run.resolve(0, Ok(json!(v)));
        t.settle();
    }
}

#[test]
fn a_for_loop_awaits_each_item_in_turn() {
    let mut t = tester();
    let run = t.start(|c| c.sum_all(svc(), keys(&["a", "skip1", "b"])));
    assert_eq!(run.pending_calls()[0].args_json(), json!({ "key": "a" }));
    feed(&mut t, &run, &[1, 2]);
    assert_eq!(run.result::<u64>(), Some(3));
    assert_eq!(t.contract().entries(), vec!["a=1", "b=2"]);
}

#[test]
fn a_loop_body_may_rebind_a_dead_name() {
    let mut t = tester();
    let run = t.start(|c| c.rebinds(svc(), "outer".try_into().unwrap()));
    assert_eq!(run.pending_calls()[0].args_json(), json!({ "key": "k0" }));
    feed(&mut t, &run, &[1, 2]);
    assert_eq!(run.result::<u64>(), Some(3));
}

#[test]
fn reservations_shrink_as_iterations_run() {
    let mut t = tester();
    let run = t.start(|c| c.sum_all(svc(), keys(&["a", "b", "c"])));
    let first = run.resume_gas().unwrap();
    feed(&mut t, &run, &[1]);
    let second = run.resume_gas().unwrap();
    feed(&mut t, &run, &[1]);
    let third = run.resume_gas().unwrap();
    assert!(first > second && second > third, "{first} {second} {third}");
    assert_eq!(first - second, second - third, "each iteration reserves the same amount");
}

#[test]
fn a_for_loop_runs_its_first_n_items() {
    let mut t = tester();
    let run = t.start(|c| c.sum_all(svc(), keys(&["a", "b", "c", "d"])));
    feed(&mut t, &run, &[1, 2, 3]);
    assert_eq!(run.result::<u64>(), Some(6));
    assert_eq!(t.contract().entries(), vec!["a=1", "b=2", "c=3"]);

    let run = t.start(|c| c.first_three(svc(), keys(&["a", "b", "c", "d"])));
    feed(&mut t, &run, &[1, 2, 3]);
    assert_eq!(run.result::<u64>(), Some(6));
    assert_eq!(
        t.contract().entries().last().map(String::as_str),
        Some("total 6"),
        "the code after the loop runs"
    );
    let bound = |l: &String| {
        l.contains("loop at crates/near-flow/tests/loops.rs:") && l.contains("reached its bound (3)")
    };
    assert!(t.trace().iter().any(bound), "{:#?}", t.trace());
}

#[test]
fn a_while_loop_stops_at_its_bound() {
    let mut t = tester();
    let run = t.start(|c| c.countdown(svc(), 3));
    feed(&mut t, &run, &[2, 1, 0]);
    assert_eq!(run.result::<u64>(), Some(3));

    let run = t.start(|c| c.countdown(svc(), 9));
    feed(&mut t, &run, &[8, 7, 6, 5]);
    assert_eq!(run.result::<u64>(), Some(4));
}

#[test]
fn a_loop_at_its_bound_never_evaluates_its_condition() {
    let mut t = tester();
    t.contract_mut().set_queue(keys(&["c", "b", "a"]));
    let run = t.start(|c| c.process_queue(svc()));
    feed(&mut t, &run, &[0, 0]);
    assert_eq!(run.result::<()>(), Some(()));
    assert_eq!(t.contract().entries(), vec!["a", "b"]);
    assert_eq!(t.contract().queue(), vec!["c"], "the third item stays queued");
}

/// A loop that starts the flow has its head in a segment of its own, so no
/// iteration resumes at the entry: only the entry decodes the parameters.
#[test]
fn only_the_entry_decodes_the_parameters() {
    let mut t = tester();
    let run = t.start(|c| c.process_queue(svc()));
    let budget = run.budget();
    let next = budget.lines.iter().any(|l| l.label == "step 2's resume receipt, in the next iteration");
    assert!(next, "the next iteration resumes past the entry:\n{budget}");
    let decodes = budget.lines.iter().filter(|l| l.label.starts_with("decoding the parameters")).count();
    assert_eq!(decodes, 1, "{budget}");
}

#[test]
fn a_plain_loop_stops_at_its_bound() {
    let mut t = tester();
    let run = t.start(|c| c.find(svc(), stack(&["x", "y", "z"])));
    feed(&mut t, &run, &[1, 9]);
    assert_eq!(run.result::<String>().as_deref(), Some("y"));

    let run = t.start(|c| c.find(svc(), stack(&["a", "b", "c", "d", "e", "f"])));
    feed(&mut t, &run, &[1, 1, 1, 1, 1]);
    assert_eq!(run.result::<String>().as_deref(), Some(""), "stopped after five reads");
}

#[test]
fn while_let_loops() {
    let mut t = tester();
    let run = t.start(|c| c.drain_stack(svc(), stack(&["a", "b"])));
    feed(&mut t, &run, &[4, 5]);
    assert_eq!(run.result::<u64>(), Some(9));
}

#[test]
fn nested_loops_and_labeled_break() {
    let mut t = tester();
    let run = t.start(|c| {
        c.grid(svc(), [["a", "b"], ["c", "stop"]].map(|r| BoundedVec::try_from(keys(&r)).unwrap()).into())
    });
    feed(&mut t, &run, &[1, 2, 3]);
    assert_eq!(run.result::<u64>(), Some(6));
}

#[test]
fn join_all_awaits_every_call_at_once() {
    let mut t = tester();
    let run = t.start(|c| c.read_all(svc(), keys(&["a", "b", "c"]).try_into().unwrap()));
    assert_eq!(run.pending_calls().len(), 3);
    for (i, v) in [1, 2, 3].into_iter().enumerate() {
        run.resolve(i, Ok(json!(v)));
    }
    t.settle();
    assert_eq!(run.result::<u64>(), Some(6));

    let run = t.start(|c| c.read_all(svc(), BoundedVec::new()));
    t.settle();
    assert_eq!(run.result::<u64>(), Some(0), "an empty join_all resumes at once");
}

/// A list longer than the bound doesn't fit a `join_all`: a flow that wants
/// the first `N` says so, with `BoundedVec::truncating`.
#[test]
fn join_all_sends_the_calls_its_list_holds() {
    let mut t = tester();
    let run = t.start(|c| c.charge_and_read(svc(), keys(&["a", "b", "c", "d", "e"])));
    let sent: Vec<_> = run.pending_calls().iter().map(|c| c.args_json()).collect();
    assert_eq!(sent, vec![json!({ "key": "a" }), json!({ "key": "b" }), json!({ "key": "c" })]);
    run.resolve(0, Ok(json!(1)));
    run.resolve(1, Err(Reverted));
    run.resolve(2, Ok(json!(1)));
    t.settle();
    assert_eq!(run.result::<usize>(), Some(3));
    assert_eq!(t.contract().entries(), vec!["debit", "refund"]);
}
