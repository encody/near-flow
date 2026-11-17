//! Flow bodies of various shapes, driven off-chain with `FlowTester`.

use near_flow::prelude::*;
#[allow(unused_imports)]
use near_flow::Unreadable;
use near_flow::{FlowTester, RunOutcome};
use near_sdk::serde_json::json;
use near_sdk::test_utils::VMContextBuilder;
use near_sdk::{near, testing_env, AccountId, PanicOnDefault};

#[near_flow::ext]
trait Svc {
    fn get(&self, key: String) -> u64;
    fn put(&mut self, key: String, value: u64);
    fn name(&self) -> String;
}

/// Adds `n` to `held`; compensating moves it to `compensated`.
#[near(serializers = [borsh])]
pub struct Hold {
    n: u64,
}

impl Compensate for Hold {
    type Contract = Lab;
    fn compensate(self, c: &mut Lab) {
        c.held -= self.n;
        c.compensated += self.n;
    }
}

#[near(contract_state)]
#[derive(PanicOnDefault)]
pub struct Lab {
    log: Vec<String>,
    held: u64,
    compensated: u64,
}

fn val(r: CallResult<u64>) -> u64 {
    r.ok().and_then(|r| r.ok()).unwrap_or(0)
}

#[near_flow::flows]
#[near]
impl Lab {
    #[init]
    pub fn new() -> Self {
        Self { log: Vec::new(), held: 0, compensated: 0 }
    }

    /// Awaits inside `match` arms (one arm awaits twice), the arms rejoin with
    /// a binding, and code after the join awaits again using locals from
    /// before the `match`.
    pub async fn classify(&mut self, svc: AccountId, key: String, mode: u8) -> Result<String, String> {
        let prefix = format!("{key}:");
        let value = match mode {
            0 => Svc::at(&svc).get(key.clone()).await.map_err(|e| e.to_string())?.unwrap_or(0),
            1 => {
                let a = val(Svc::at(&svc).get(key.clone()).await);
                let b = val(Svc::at(&svc).get(format!("{key}2")).await);
                a + b
            }
            _ => 7,
        };
        self.log.push(format!("{prefix}{value}"));
        let name = Svc::at(&svc).name().await.ok().and_then(|r| r.ok()).unwrap_or_default();
        Ok(format!("{name}/{prefix}{value}"))
    }

    /// Two awaits in one statement.
    pub async fn sum_two(&mut self, svc: AccountId) -> u64 {
        let total = val(Svc::at(&svc).get("a".into()).await) + val(Svc::at(&svc).get("b".into()).await);
        total
    }

    /// An `else if` chain where some branches await, an early `return` after
    /// an await, and a unit result.
    pub async fn ladder(&mut self, svc: AccountId, n: u64) {
        if n == 0 {
            self.log.push("zero".into());
        } else if n == 1 {
            Svc::at(&svc).put("one".into(), 1).await.ok();
            self.log.push("one".into());
        } else {
            let r = Svc::at(&svc).put("many".into(), n).await;
            if r.is_err() {
                self.log.push("failed".into());
                return;
            }
            self.log.push(format!("many {n}"));
        }
        self.log.push("end".into());
    }

    /// `?` on `Option` and a mutable local carried across awaits.
    pub async fn maybe(&mut self, svc: AccountId) -> Option<u64> {
        let mut acc = 1u64;
        let v = Svc::at(&svc).get("x".into()).await.ok()?.ok()?;
        acc += v;
        let w = Svc::at(&svc).get("y".into()).await.ok()?.ok()?;
        acc *= w;
        Some(acc)
    }

    /// A guard carried across two awaits; the step after either may panic.
    pub async fn hold(&mut self, svc: AccountId, n: u64, panic_at: u8) -> Result<u64, String> {
        self.held += n;
        let h = Hold { n }.guard();
        let _ = Svc::at(&svc).get("1".into()).await;
        self.log.push("after 1".into());
        if panic_at == 1 {
            panic!("boom at 1");
        }
        let r = Svc::at(&svc).get("2".into()).await;
        self.log.push("after 2".into());
        if panic_at == 2 {
            panic!("boom at 2");
        }
        Ok(h.n + val(r))
    }

    /// Outcome-based defaults: kept on `Ok`, compensated on `Err`, with the
    /// explicit resolutions for the unusual cases.
    pub async fn outcome(&mut self, svc: AccountId, n: u64, mode: u8) -> Result<u64, String> {
        self.held += n;
        let _h = Hold { n }.guard(); // not used after the await: `_` keeps it armed
        let r = Svc::at(&svc).put("k".into(), n).await;
        match mode {
            0 => Ok(n),                                    // kept
            1 => r.map(|()| n).map_err(|e| e.to_string()), // compensated iff reverted
            2 => {
                _h.commit(); // Err, but keep the effect
                Err("committed".into())
            }
            3 => {
                _h.compensate(self); // Ok, but undo it
                Ok(0)
            }
            _ => Err("plain error".into()), // compensated
        }
    }

    /// Fails in step 0, after arming a guard: compensated in the same receipt.
    pub async fn fail_early(&mut self, n: u64) -> Result<(), String> {
        self.held += n;
        let _h = Hold { n }.guard();
        Err("early".into())
    }

    /// Bug: the guard is dropped mid-flow. The safety net panics.
    pub async fn drops_guard(&mut self, svc: AccountId, n: u64) -> Result<(), String> {
        self.held += n;
        let _carried = Hold { n }.guard();
        let _ = Svc::at(&svc).get("x".into()).await;
        self.held += 1;
        let dropped = Hold { n: 1 }.guard();
        drop(dropped);
        Ok(())
    }

    /// Bug: a guard named without `_` and not used after the `.await` is not
    /// carried, so it is dropped at the `.await`.
    pub async fn forgets_guard(&mut self, svc: AccountId) -> Result<(), String> {
        let h = Hold { n: 0 }.guard();
        let _ = Svc::at(&svc).get("x".into()).await;
        Ok(())
    }

    /// Fire and forget; no await at all.
    pub async fn fire(&mut self, svc: AccountId) -> u8 {
        Svc::at(&svc).put("x".into(), 1).detach();
        3
    }

    /// A block statement that awaits, then the tail awaits.
    pub async fn block_then_tail(&mut self, svc: AccountId) -> Result<u64, String> {
        {
            let k = String::from("k");
            Svc::at(&svc).put(k, 5).await.map_err(|e| e.to_string())?;
        }
        Svc::at(&svc).get("k".into()).await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())
    }

    pub fn log(&self) -> Vec<String> {
        self.log.clone()
    }
}

fn svc() -> AccountId {
    "svc.near".parse().unwrap()
}

fn tester() -> FlowTester<Lab> {
    testing_env!(VMContextBuilder::new()
        .current_account_id("lab.near".parse().unwrap())
        .predecessor_account_id("user.near".parse().unwrap())
        .build());
    FlowTester::new(Lab::new())
}

#[test]
fn match_arms_await_and_rejoin() {
    let mut t = tester();

    // mode 0: one await in the arm, then the post-join await.
    let run = t.start(|c| c.classify(svc(), "k".into(), 0));
    assert_eq!(run.pending_calls()[0].args_json(), json!({ "key": "k" }));
    run.resolve(0, Ok(json!(4)));
    t.settle();
    assert_eq!(run.pending_calls()[0].method, "name");
    run.resolve(0, Ok(json!("svc")));
    t.settle();
    assert_eq!(run.result::<String>().unwrap(), "svc/k:4");

    // mode 1: two awaits in the arm.
    let run = t.start(|c| c.classify(svc(), "k".into(), 1));
    run.resolve(0, Ok(json!(4)));
    t.settle();
    assert_eq!(run.pending_calls()[0].args_json(), json!({ "key": "k2" }));
    run.resolve(0, Ok(json!(5)));
    t.settle();
    run.resolve(0, Ok(json!("s")));
    t.settle();
    assert_eq!(run.result::<String>().unwrap(), "s/k:9");

    // mode 2: the arm does not await; the join runs in the same receipt.
    let run = t.start(|c| c.classify(svc(), "k".into(), 2));
    assert_eq!(run.pending_calls()[0].method, "name");
    run.revert(0);
    t.settle();
    assert_eq!(run.result::<String>().unwrap(), "/k:7");

    // `?` on a failed call inside an arm ends the flow.
    let run = t.start(|c| c.classify(svc(), "k".into(), 0));
    run.revert(0);
    t.settle();
    assert_eq!(run.error().unwrap(), "the called receipt reverted");

    assert_eq!(t.contract().log(), vec!["k:4", "k:9", "k:7"]);
}

#[test]
fn two_awaits_in_one_statement() {
    let mut t = tester();
    let run = t.start(|c| c.sum_two(svc()));
    assert_eq!(run.pending_calls()[0].args_json(), json!({ "key": "a" }));
    run.resolve(0, Ok(json!(2)));
    t.settle();
    assert_eq!(run.pending_calls()[0].args_json(), json!({ "key": "b" }));
    run.resolve(0, Ok(json!(40)));
    t.settle();
    assert_eq!(run.result::<u64>(), Some(42));
}

#[test]
fn else_if_chain_and_early_return() {
    let mut t = tester();
    let run = t.start(|c| c.ladder(svc(), 0));
    assert!(run.is_done());

    let run = t.start(|c| c.ladder(svc(), 1));
    run.succeed(0);
    t.settle();
    assert!(run.is_done());

    let run = t.start(|c| c.ladder(svc(), 5));
    assert_eq!(run.pending_calls()[0].args_json(), json!({ "key": "many", "value": 5 }));
    run.succeed(0);
    t.settle();

    let run = t.start(|c| c.ladder(svc(), 6));
    run.revert(0);
    t.settle();
    assert_eq!(run.result::<()>(), Some(()));

    assert_eq!(t.contract().log(), vec!["zero", "end", "one", "end", "many 5", "end", "failed"]);
}

#[test]
fn option_flow() {
    let mut t = tester();
    let run = t.start(|c| c.maybe(svc()));
    run.resolve(0, Ok(json!(2)));
    t.settle();
    run.resolve(0, Ok(json!(5)));
    t.settle();
    assert_eq!(run.result::<Option<u64>>(), Some(Some(15)));

    let run = t.start(|c| c.maybe(svc()));
    run.revert(0);
    t.settle();
    assert_eq!(run.result::<Option<u64>>(), Some(None));
}

#[test]
fn real_panics_revert_the_step_and_compensate_guards() {
    let mut t = tester();

    let run = t.start(|c| c.hold(svc(), 10, 1));
    run.resolve(0, Ok(json!(1)));
    t.settle();
    let err = run.error().unwrap();
    assert!(err.contains("step 1 panicked: boom at 1"), "{err}");
    assert_eq!((t.contract().held, t.contract().compensated), (0, 10));
    // The panicking step's own write was reverted.
    assert!(t.contract().log().is_empty());

    let run = t.start(|c| c.hold(svc(), 20, 2));
    run.resolve(0, Ok(json!(1)));
    t.settle();
    run.resolve(0, Ok(json!(1)));
    t.settle();
    assert!(run.error().unwrap().contains("boom at 2"));
    assert_eq!((t.contract().held, t.contract().compensated), (0, 30));
    assert_eq!(t.contract().log(), vec!["after 1"]);

    // No panic: the flow ends `Ok`, so the guard is kept.
    let run = t.start(|c| c.hold(svc(), 1, 0));
    run.succeed(0);
    t.settle();
    run.resolve(0, Ok(json!(41)));
    t.settle();
    assert_eq!(run.result::<u64>(), Some(42));
    assert_eq!((t.contract().held, t.contract().compensated), (1, 30));
}

fn outcome_of(mode: u8, revert: bool) -> (Option<String>, u64, u64) {
    let mut t = tester();
    let run = t.start(|c| c.outcome(svc(), 5, mode));
    if revert {
        run.revert(0);
    } else {
        run.succeed(0);
    }
    t.settle();
    let c = t.contract();
    (run.error(), c.held, c.compensated)
}

#[test]
fn guards_resolve_by_outcome() {
    assert_eq!(outcome_of(0, false), (None, 5, 0), "Ok: kept");
    assert_eq!(outcome_of(1, false), (None, 5, 0), "Ok: kept");
    assert_eq!(outcome_of(1, true), (Some("the called receipt reverted".into()), 0, 5), "Err: compensated");
    assert_eq!(outcome_of(2, false), (Some("committed".into()), 5, 0), "Err + commit: kept");
    assert_eq!(outcome_of(3, false), (None, 0, 5), "Ok + compensate: undone");
    assert_eq!(outcome_of(4, false), (Some("plain error".into()), 0, 5), "Err: compensated");
}

#[test]
fn err_in_step_zero_compensates_in_the_same_receipt() {
    let mut t = tester();
    let run = t.start(|c| c.fail_early(9));
    assert_eq!(run.error().unwrap(), "early");
    assert_eq!((t.contract().held, t.contract().compensated), (0, 9));
}

#[test]
fn dropping_a_guard_mid_flow_fails_the_step_and_compensates_carried_guards() {
    let mut t = tester();
    let run = t.start(|c| c.drops_guard(svc(), 4));
    assert_eq!(t.contract().held, 4);
    run.succeed(0);
    t.settle();
    let err = run.error().unwrap();
    assert!(err.contains("was dropped before its flow ended"), "{err}");
    // The step's writes were reverted; the carried guard was compensated.
    assert_eq!((t.contract().held, t.contract().compensated), (0, 4));
}

#[test]
#[should_panic(expected = "was dropped before its flow ended")]
fn a_guard_not_carried_across_an_await_is_caught() {
    let mut t = tester();
    t.start(|c| c.forgets_guard(svc()));
}

#[test]
fn detached_calls_are_recorded() {
    let mut t = tester();
    let run = t.start(|c| c.fire(svc()));
    assert_eq!(run.result::<u8>(), Some(3));
    let detached = t.take_detached();
    assert_eq!(detached.len(), 1);
    assert_eq!(detached[0].method, "put");
}

#[test]
fn block_statement_then_awaiting_tail() {
    let mut t = tester();
    let run = t.start(|c| c.block_then_tail(svc()));
    assert_eq!(run.pending_calls()[0].args_json(), json!({ "key": "k", "value": 5 }));
    run.succeed(0);
    t.settle();
    run.resolve(0, Ok(json!(5)));
    t.settle();
    assert_eq!(run.result::<u64>(), Some(5));
    assert!(matches!(run.outcome(), RunOutcome::Done(_)));
}

#[test]
fn undecodable_and_too_long_results() {
    let mut t = tester();
    let run = t.start(|c| c.block_then_tail(svc()));
    run.succeed(0);
    t.settle();
    run.resolve_unreadable(0, Unreadable::TooLong(1 << 20));
    t.settle();
    assert_eq!(run.error().unwrap(), "the call committed but its result was too long (1048576 bytes)");

    // A `Call<()>` ignores its result bytes.
    let run = t.start(|c| c.block_then_tail(svc()));
    run.resolve(0, Ok(json!("not unit")));
    t.settle();
    run.resolve(0, Ok(json!("not a number")));
    t.settle();
    assert!(run.error().unwrap().contains("could not be decoded"));
}
