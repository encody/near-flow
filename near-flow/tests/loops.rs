//! Loops containing `.await`, and `join_all`.

use near_flow::prelude::*;
use near_flow::FlowTester;
use near_sdk::serde_json::json;
use near_sdk::test_utils::VMContextBuilder;
use near_sdk::{near, testing_env, AccountId, PanicOnDefault};

#[near_flow::ext(ext_svc)]
pub trait Svc {
    fn get(&self, key: String) -> u64;
}

#[near(contract_state)]
#[derive(PanicOnDefault)]
pub struct Loops {
    log: Vec<String>,
    queue: Vec<String>,
}

fn val(r: CallResult<u64>) -> u64 {
    r.ok().and_then(|r| r.ok()).unwrap_or(0)
}

#[near_flow::flows]
#[near]
impl Loops {
    #[init]
    pub fn new() -> Self {
        Self { log: Vec::new(), queue: Vec::new() }
    }

    /// Reads each key in turn; keys starting with `skip` are skipped without
    /// an `.await`.
    pub async fn sum_all(&mut self, svc: AccountId, keys: Vec<String>) -> u64 {
        let mut total = 0u64;
        #[max_iterations(3, on_overrun = fail)]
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

    /// Reads up to three keys and stops quietly after that.
    pub async fn first_three(&mut self, svc: AccountId, keys: Vec<String>) -> u64 {
        let mut total = 0u64;
        #[max_iterations(3, on_overrun = break)]
        for key in keys {
            total += val(ext_svc::ext_awaitable(svc.clone()).get(key).await);
        }
        self.log.push(format!("total {total}"));
        total
    }

    /// Reads `n`, `n - 1`, .. until a read returns 0.
    pub async fn countdown(&mut self, svc: AccountId, mut n: u64) -> u64 {
        let mut reads = 0u64;
        #[max_iterations(4, on_overrun = fail)]
        while n > 0 {
            n = val(ext_svc::ext_awaitable(svc.clone()).get(format!("{n}")).await);
            reads += 1;
        }
        reads
    }

    /// The first key whose value is over 5, from a `loop`'s `break` value.
    pub async fn find(&mut self, svc: AccountId, keys: Vec<String>) -> String {
        let mut keys = keys;
        let found = #[max_iterations(5, on_overrun = fail)]
        loop {
            let Some(key) = keys.pop() else {
                break String::new();
            };
            if val(ext_svc::ext_awaitable(svc.clone()).get(key.clone()).await) > 5 {
                break key;
            }
        };
        found
    }

    /// `while let` over a stack.
    pub async fn drain_stack(&mut self, svc: AccountId, mut stack: Vec<String>) -> u64 {
        let mut total = 0;
        #[max_iterations(3, on_overrun = fail)]
        while let Some(key) = stack.pop() {
            total += val(ext_svc::ext_awaitable(svc.clone()).get(key).await);
        }
        total
    }

    /// Pops from stored state in the loop condition.
    pub async fn process_queue(&mut self, svc: AccountId) {
        #[max_iterations(2, on_overrun = fail)]
        while let Some(key) = self.queue.pop() {
            let _ = ext_svc::ext_awaitable(svc.clone()).get(key.clone()).await;
            self.log.push(key);
        }
    }

    /// Nested loops, with a labeled `break` from the inner one.
    pub async fn grid(&mut self, svc: AccountId, rows: Vec<Vec<String>>) -> u64 {
        let mut total = 0;
        #[max_iterations(2, on_overrun = fail)]
        'rows: for row in rows {
            #[max_iterations(2, on_overrun = fail)]
            for key in row {
                if key == "stop" {
                    break 'rows;
                }
                total += val(ext_svc::ext_awaitable(svc.clone()).get(key).await);
            }
        }
        total
    }

    /// All keys at once.
    pub async fn read_all(&mut self, svc: AccountId, keys: Vec<String>) -> u64 {
        let results =
            join_all::<3, _>(keys.into_iter().map(|k| ext_svc::ext_awaitable(svc.clone()).get(k))).await;
        results.into_iter().map(val).sum()
    }

    /// Debits before reading, and refunds each read that didn't happen.
    pub async fn charge_and_read(&mut self, svc: AccountId, keys: Vec<String>) -> usize {
        self.log.push("debit".to_owned());
        let results =
            join_all::<3, _>(keys.into_iter().map(|k| ext_svc::ext_awaitable(svc.clone()).get(k))).await;
        for r in &results {
            if r.is_err() {
                self.log.push("refund".to_owned());
            }
        }
        results.len()
    }

    pub fn set_queue(&mut self, queue: Vec<String>) {
        self.queue = queue;
    }

    pub fn queue(&self) -> Vec<String> {
        self.queue.clone()
    }

    pub fn log(&self) -> Vec<String> {
        self.log.clone()
    }
}

fn svc() -> AccountId {
    "svc.near".parse().unwrap()
}

fn keys(k: &[&str]) -> Vec<String> {
    k.iter().map(|s| (*s).to_owned()).collect()
}

fn tester() -> FlowTester<Loops> {
    testing_env!(VMContextBuilder::new()
        .current_account_id("loops.near".parse().unwrap())
        .predecessor_account_id("user.near".parse().unwrap())
        .build());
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
    assert_eq!(t.contract().log(), vec!["a=1", "b=2"]);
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
fn on_overrun_fail_commits_the_iterations_that_ran() {
    let mut t = tester();
    let run = t.start(|c| c.sum_all(svc(), keys(&["a", "b", "c", "d"])));
    feed(&mut t, &run, &[1, 2, 3]);
    let err = run.error().unwrap();
    assert!(
        err.contains("loop at near-flow/tests/loops.rs:") && err.contains("exceeded max_iterations(3)"),
        "{err}"
    );
    assert_eq!(t.contract().log(), vec!["a=1", "b=2", "c=3"], "iteration 3's work stands");
}

#[test]
fn on_overrun_break_continues_after_the_loop() {
    let mut t = tester();
    let run = t.start(|c| c.first_three(svc(), keys(&["a", "b", "c", "d"])));
    feed(&mut t, &run, &[1, 2, 3]);
    assert_eq!(run.result::<u64>(), Some(6));
    assert_eq!(t.contract().log(), vec!["total 6"]);
}

#[test]
fn while_loops_check_the_bound_when_another_iteration_would_start() {
    let mut t = tester();
    let run = t.start(|c| c.countdown(svc(), 3));
    feed(&mut t, &run, &[2, 1, 0]);
    assert_eq!(run.result::<u64>(), Some(3));

    let run = t.start(|c| c.countdown(svc(), 9));
    feed(&mut t, &run, &[8, 7, 6, 5]);
    assert!(run.error().unwrap().contains("exceeded max_iterations(4)"));

    let run = t.start(|c| c.countdown(svc(), 4));
    feed(&mut t, &run, &[3, 2, 1, 0]);
    assert!(
        run.error().unwrap().contains("exceeded max_iterations(4)"),
        "the bound is checked before the condition, which would have ended the loop"
    );
}

#[test]
fn an_overrun_leaves_the_condition_unevaluated() {
    let mut t = tester();
    t.contract_mut().set_queue(keys(&["c", "b", "a"]));
    let run = t.start(|c| c.process_queue(svc()));
    feed(&mut t, &run, &[0, 0]);
    assert!(run.error().unwrap().contains("exceeded max_iterations(2)"));
    assert_eq!(t.contract().log(), vec!["a", "b"]);
    assert_eq!(t.contract().queue(), vec!["c"], "the third item stays queued");
}

#[test]
fn loop_values_come_from_break() {
    let mut t = tester();
    let run = t.start(|c| c.find(svc(), keys(&["x", "y", "z"])));
    feed(&mut t, &run, &[1, 9]);
    assert_eq!(run.result::<String>().as_deref(), Some("y"));

    let run = t.start(|c| c.find(svc(), keys(&["x"])));
    feed(&mut t, &run, &[1]);
    assert_eq!(run.result::<String>().as_deref(), Some(""));
}

#[test]
fn while_let_loops() {
    let mut t = tester();
    let run = t.start(|c| c.drain_stack(svc(), keys(&["a", "b"])));
    feed(&mut t, &run, &[4, 5]);
    assert_eq!(run.result::<u64>(), Some(9));
}

#[test]
fn nested_loops_and_labeled_break() {
    let mut t = tester();
    let run = t.start(|c| c.grid(svc(), vec![keys(&["a", "b"]), keys(&["c", "stop"])]));
    feed(&mut t, &run, &[1, 2, 3]);
    assert_eq!(run.result::<u64>(), Some(6));
}

#[test]
fn join_all_awaits_every_call_at_once() {
    let mut t = tester();
    let run = t.start(|c| c.read_all(svc(), keys(&["a", "b", "c"])));
    assert_eq!(run.pending_calls().len(), 3);
    for (i, v) in [1, 2, 3].into_iter().enumerate() {
        run.resolve(i, Ok(json!(v)));
    }
    t.settle();
    assert_eq!(run.result::<u64>(), Some(6));

    let run = t.start(|c| c.read_all(svc(), Vec::new()));
    t.settle();
    assert_eq!(run.result::<u64>(), Some(0), "an empty join_all resumes at once");
}

#[test]
fn join_all_over_its_bound_sends_nothing_and_resolves_every_call_as_reverted() {
    let mut t = tester();
    let run = t.start(|c| c.charge_and_read(svc(), keys(&["a", "b", "c", "d", "e"])));
    assert!(run.pending_calls().is_empty());
    t.settle();
    assert!(t.take_detached().is_empty());
    assert_eq!(run.result::<usize>(), Some(4), "N + 1 results");
    assert_eq!(t.contract().log(), vec!["debit", "refund", "refund", "refund", "refund"]);
}
