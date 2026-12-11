//! Flow bodies of various shapes, driven off-chain with `FlowTester`.

// These contracts have no `flow-gas.lock`, so every flow warns of its gaps.
#![allow(deprecated)]

use near_flow::prelude::*;
use near_flow::Unreadable;
use near_flow::{FlowTester, RunOutcome};
use near_sdk::serde_json::json;
use near_sdk::test_utils::VMContextBuilder;
use near_sdk::{near, testing_env, AccountId, Gas, PanicOnDefault};

#[near_flow::ext(ext_svc)]
pub trait Svc {
    fn get(&self, key: String) -> u64;
    fn put(&mut self, key: String, value: u64);
    fn name(&self) -> String;
}

#[near(contract_state)]
#[derive(PanicOnDefault)]
pub struct Lab {
    log: Vec<String>,
    held: u64,
    refunded: u64,
    locks: Locks<String>,
}

fn val(r: CallResult<u64>) -> u64 {
    r.ok().and_then(|r| r.ok()).unwrap_or(0)
}

fn add(a: u64, r: CallResult<u64>) -> u64 {
    a + val(r)
}

#[near_flow::flow(max_result_len = 64)]
#[near]
impl Lab {
    #[init]
    pub fn new() -> Self {
        Self { log: Vec::new(), held: 0, refunded: 0, locks: Locks::new(b"l".to_vec()) }
    }

    /// Awaits inside `match` arms (one arm awaits twice), the arms rejoin with
    /// a binding, and code after the join awaits again using locals from
    /// before the `match`.
    /// `key` and `prefix` are carried without a bound.
    pub async fn classify(
        &mut self,
        svc: AccountId,
        #[flow(unbounded)] key: String,
        mode: u8,
    ) -> Result<String, String> {
        #[flow(unbounded)]
        let prefix = format!("{key}:");
        let value = match mode {
            0 => ext_svc::ext_awaitable(svc.clone())
                .get(key.clone())
                .await
                .map_err(|e| e.to_string())?
                .unwrap_or(0),
            1 => {
                let a = val(ext_svc::ext_awaitable(svc.clone()).get(key.clone()).await);
                let b = val(ext_svc::ext_awaitable(svc.clone()).get(format!("{key}2")).await);
                a + b
            }
            _ => 7,
        };
        self.log.push(format!("{prefix}{value}"));
        let name =
            ext_svc::ext_awaitable(svc.clone()).name().await.ok().and_then(|r| r.ok()).unwrap_or_default();
        Ok(format!("{name}/{prefix}{value}"))
    }

    /// A local evaluated before the `.await` in the same statement is
    /// fine: it has the same value either side.
    pub async fn sum_two(&mut self, svc: AccountId) -> u64 {
        let a = val(ext_svc::ext_awaitable(svc.clone()).get("a".into()).await);
        let total = add(a, ext_svc::ext_awaitable(svc.clone()).get("b".into()).await);
        total
    }

    /// A local moved into the call and bound again after the `.await` has no
    /// value across it, so it isn't carried (nor needs a bound).
    pub async fn rebind(&mut self, svc: AccountId, key: String) -> String {
        let n = val(ext_svc::ext_awaitable(svc.clone()).get(key).await);
        let key = format!("k{n}");
        key
    }

    /// Nor is one the branches' value binds again.
    pub async fn rebind_in_branch(&mut self, svc: AccountId, key: String, call: bool) -> String {
        let moved = key;
        let key =
            if call { val(ext_svc::ext_awaitable(svc.clone()).get(moved).await).to_string() } else { moved };
        key
    }

    /// An `else if` chain where some branches await, an early `return` after
    /// an await, and a unit result.
    pub async fn ladder(&mut self, svc: AccountId, n: u64) {
        if n == 0 {
            self.log.push("zero".into());
        } else if n == 1 {
            ext_svc::ext_awaitable(svc.clone()).put("one".into(), 1).await.ok();
            self.log.push("one".into());
        } else {
            let r = ext_svc::ext_awaitable(svc.clone()).put("many".into(), n).await;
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
        let v = ext_svc::ext_awaitable(svc.clone()).get("x".into()).await.ok()?.ok()?;
        acc += v;
        let w = ext_svc::ext_awaitable(svc.clone()).get("y".into()).await.ok()?.ok()?;
        acc *= w;
        Some(acc)
    }

    /// Holds `n` across two awaits; the step after either may panic.
    pub async fn hold(&mut self, svc: AccountId, n: u64, panic_at: u8) -> Result<u64, String> {
        self.held += n;
        let _ = ext_svc::ext_awaitable(svc.clone()).get("1".into()).await;
        self.log.push("after 1".into());
        if panic_at == 1 {
            panic!("boom at 1");
        }
        let r = ext_svc::ext_awaitable(svc.clone()).get("2".into()).await;
        self.log.push("after 2".into());
        if panic_at == 2 {
            panic!("boom at 2");
        }
        Ok(n + val(r))
    }

    /// Compensation as ordinary code: `let ... else` on a `Call<()>`, then a
    /// `match` with all three outcomes of a value call.
    pub async fn reserve(&mut self, svc: AccountId, n: u64) -> Result<u64, String> {
        self.held += n;
        let Ok(_) = ext_svc::ext_awaitable(svc.clone()).put("k".into(), n).await else {
            self.held -= n;
            self.refunded += n;
            return Err("put reverted".into());
        };
        match ext_svc::ext_awaitable(svc.clone()).get("k".into()).await {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(_unreadable)) => Err("unreadable; reservation kept".into()),
            Err(Reverted) => {
                self.held -= n;
                self.refunded += n;
                Err("get reverted".into())
            }
        }
    }

    /// `Err` in step 0 reverts the step.
    pub async fn fail_early(&mut self, n: u64) -> Result<(), String> {
        self.held += n;
        Err("early".into())
    }

    /// Takes a lock across an `.await`; ends according to `end`.
    pub async fn locked(&mut self, svc: AccountId, key: BoundedString<16>, end: u8) -> Result<(), String> {
        self.locks.acquire(&key.to_string()).map_err(|e| e.to_string())?;
        let _ = ext_svc::ext_awaitable(svc.clone()).get(key.to_string()).await;
        match end {
            0 => Ok(()),
            1 => Err("asked to fail".into()),
            2 => panic!("asked to panic"),
            _ => {
                self.locks.release(&key.to_string());
                let _ = ext_svc::ext_awaitable(svc.clone()).get(key.into()).await;
                Ok(())
            }
        }
    }

    /// `.raw()` skips decoding.
    pub async fn raw_len(&mut self, svc: AccountId) -> Result<u64, String> {
        let Ok(bytes) = ext_svc::ext_awaitable(svc).name().raw().await else {
            return Err("reverted".into());
        };
        Ok(bytes.map_err(|e| e.to_string())?.len() as u64)
    }

    /// An inline-built promise with a Borsh result, and a per-call cap.
    pub async fn borsh_snapshot(&mut self, svc: AccountId, cap: u64) -> Result<u64, String> {
        let Ok(Ok(v)) = near_sdk::Promise::new(svc)
            .function_call(
                "snapshot".to_string(),
                vec![],
                near_sdk::NearToken::from_yoctonear(0),
                near_sdk::Gas::from_tgas(5),
            )
            .returns_borsh::<u64>()
            .max_result_len(cap as usize)
            .await
        else {
            return Err("unavailable".into());
        };
        Ok(v)
    }

    pub fn is_locked(&self, key: String) -> bool {
        self.locks.is_locked(&key)
    }

    /// Fire and forget; no await at all.
    pub async fn fire(&mut self, svc: AccountId) -> u8 {
        ext_svc::ext_awaitable(svc.clone()).put("x".into(), 1).detach();
        3
    }

    /// A block statement that awaits, then the tail awaits.
    pub async fn block_then_tail(&mut self, svc: AccountId) -> Result<u64, String> {
        {
            let k = String::from("k");
            let _ = ext_svc::ext_awaitable(svc.clone()).put(k, 5).await.map_err(|e| e.to_string())?;
        }
        ext_svc::ext_awaitable(svc.clone())
            .get("k".into())
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())
    }

    /// One branch awaits, the other returns early.
    pub async fn await_or_return(&mut self, svc: AccountId, go: bool) -> Result<u64, String> {
        let v = if go {
            ext_svc::ext_awaitable(svc).get("k".into()).await.map_err(|e| e.to_string())?.unwrap_or(0)
        } else {
            return Err("not going".into());
        };
        Ok(v + 1)
    }

    /// An item nested in a flow keeps its own `self`.
    pub async fn nested_item(&mut self, svc: AccountId) -> u64 {
        struct Doubled(u64);
        impl Doubled {
            fn get(&self) -> u64 {
                self.0 * 2
            }
        }
        let got = ext_svc::ext_awaitable(svc).get("i".into()).await;
        Doubled(self.held + got.ok().and_then(Result::ok).unwrap_or(0)).get()
    }

    pub async fn no_await(&mut self) -> u64 {
        1
    }

    /// Calls another flow's entry method, which a receipt running a flow
    /// refuses.
    pub async fn nested(&mut self, svc: AccountId) -> Result<(), String> {
        self.locks.acquire(&"n".to_string()).map_err(|e| e.to_string())?;
        let _ = self.no_await();
        let _ = ext_svc::ext_awaitable(svc).get("n".into()).await;
        Ok(())
    }

    /// Takes its first lock after an `.await`, then panics.
    pub async fn lock_then_panic(&mut self, svc: AccountId) {
        let _ = ext_svc::ext_awaitable(svc).get("p".into()).await;
        let _ = self.locks.acquire(&"p".to_string());
        panic!("after acquiring");
    }

    /// Detached calls whose run-time order differs from where they're
    /// written: each may ask for its own plan.
    pub async fn detach_either(&mut self, svc: AccountId, small: bool) -> u8 {
        if small {
            ext_svc::ext_awaitable(svc.clone()).put("s".into(), 1).reserve_gas(Gas::from_tgas(5)).detach();
        } else {
            ext_svc::ext_awaitable(svc.clone()).put("l".into(), 1).reserve_gas(Gas::from_tgas(50)).detach();
        }
        let n = val(ext_svc::ext_awaitable(svc.clone()).get("n".into()).await);
        for i in 0..n {
            ext_svc::ext_awaitable(svc.clone())
                .put(format!("{i}"), i)
                .reserve_gas(Gas::from_tgas(5))
                .detach();
        }
        1
    }

    /// A branch that ends in a bare (imported) `panic_str` diverges.
    pub async fn bare_panic(&mut self, svc: AccountId, ok: bool) -> u64 {
        use near_sdk::env::panic_str;
        let v = if ok {
            val(ext_svc::ext_awaitable(svc.clone()).get("v".into()).await)
        } else {
            panic_str("not ok");
        };
        v + 1
    }

    /// A flow compiled out: everything `#[flow]` generates for it goes too.
    #[cfg(any())]
    pub async fn compiled_out(&mut self, svc: AccountId) -> u64 {
        near_flow::exact_gas!(Gas::from_tgas(1));
        val(ext_svc::ext_awaitable(svc).get("x".into()).reserve_gas(Gas::from_tgas(3)).await)
    }

    /// Gas settings at the cost site.
    pub async fn reserved(&mut self, svc: AccountId) -> u64 {
        near_flow::reserve_gas!(Gas::from_tgas(40));
        ext_svc::ext_awaitable(svc.clone()).put("d".into(), 1).reserve_gas(Gas::from_tgas(7)).detach();
        let (a, b) = join!(
            ext_svc::ext_awaitable(svc.clone()).get("a".into()).reserve_gas(Gas::from_tgas(30)),
            ext_svc::ext_awaitable(svc.clone()).get("b".into()).exact_gas(Gas::from_tgas(4)),
        )
        .await;
        val(a) + val(b)
    }

    /// A gas setting built in a helper.
    pub async fn hidden_gas(&mut self, svc: AccountId) -> u64 {
        val(hidden(svc).await)
    }

    pub fn acquire_outside_flow(&mut self) {
        let _ = self.locks.acquire(&"o".to_string());
    }

    pub fn reserve_outside_flow(&mut self) {
        near_flow::reserve_gas!(Gas::from_tgas(1));
    }

    pub fn log(&self) -> Vec<String> {
        self.log.clone()
    }
}

fn hidden(svc: AccountId) -> near_flow::Call<u64> {
    ext_svc::ext_awaitable(svc).get("h".into()).reserve_gas(Gas::from_tgas(200))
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
fn a_moved_local_bound_again_is_not_carried() {
    let mut t = tester();
    let run = t.start(|c| c.rebind(svc(), "a".into()));
    run.resolve(0, Ok(json!(7)));
    t.settle();
    assert_eq!(run.result::<String>().unwrap(), "k7");
    let run = t.start(|c| c.rebind_in_branch(svc(), "a".into(), true));
    run.resolve(0, Ok(json!(7)));
    t.settle();
    assert_eq!(run.result::<String>().unwrap(), "7");
    let run = t.start(|c| c.rebind_in_branch(svc(), "a".into(), false));
    assert_eq!(run.result::<String>().unwrap(), "a");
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
fn real_panics_revert_only_the_panicking_step() {
    let mut t = tester();

    let run = t.start(|c| c.hold(svc(), 10, 1));
    run.resolve(0, Ok(json!(1)));
    t.settle();
    let err = run.error().unwrap();
    assert!(err.contains("step 1 panicked: boom at 1"), "{err}");
    // Step 0's write committed; the panicking step's write reverted.
    assert_eq!(t.contract().held, 10);
    assert!(t.contract().log().is_empty());

    let run = t.start(|c| c.hold(svc(), 20, 2));
    run.resolve(0, Ok(json!(1)));
    t.settle();
    run.resolve(0, Ok(json!(1)));
    t.settle();
    assert!(run.error().unwrap().contains("boom at 2"));
    assert_eq!(t.contract().log(), vec!["after 1"]);

    let run = t.start(|c| c.hold(svc(), 1, 0));
    run.succeed(0);
    t.settle();
    run.resolve(0, Ok(json!(41)));
    t.settle();
    assert_eq!(run.result::<u64>(), Some(42));
}

fn reserve_with(
    first: Option<bool>,
    second: Option<Result<near_sdk::serde_json::Value, ()>>,
) -> (Option<String>, u64, u64) {
    let mut t = tester();
    let run = t.start(|c| c.reserve(svc(), 5));
    match first {
        Some(true) => run.succeed(0),
        _ => run.revert(0),
    }
    t.settle();
    match second {
        Some(Ok(v)) => {
            run.resolve(0, Ok(v));
            t.settle();
        }
        Some(Err(())) => {
            run.revert(0);
            t.settle();
        }
        None => {}
    }
    let c = t.contract();
    (run.error(), c.held, c.refunded)
}

#[test]
fn compensation_is_ordinary_code() {
    assert_eq!(reserve_with(Some(false), None), (Some("put reverted".into()), 0, 5));
    assert_eq!(reserve_with(Some(true), Some(Ok(json!(7)))), (None, 5, 0));
    assert_eq!(
        reserve_with(Some(true), Some(Ok(json!("garbage")))),
        (Some("unreadable; reservation kept".into()), 5, 0)
    );
    assert_eq!(reserve_with(Some(true), Some(Err(()))), (Some("get reverted".into()), 0, 5));
}

#[test]
fn err_in_step_zero_reverts_the_step() {
    let mut t = tester();
    let run = t.start(|c| c.fail_early(9));
    assert_eq!(run.error().unwrap(), "early");
    assert_eq!(t.contract().held, 0);
}

#[test]
fn locks_are_released_on_every_exit() {
    for end in [0u8, 1, 2] {
        let mut t = tester();
        let run = t.start(|c| c.locked(svc(), "k".try_into().unwrap(), end));
        assert!(t.contract().is_locked("k".into()));
        let (_, busy) = t.interleave(|c| c.locked(svc(), "k".try_into().unwrap(), 0));
        assert_eq!(busy.unwrap().error().unwrap(), "locked since 0");
        run.succeed(0);
        t.settle();
        assert_eq!(run.is_done(), end == 0, "end {end}");
        assert!(!t.contract().is_locked("k".into()), "end {end}");
    }

    // Released early, before the flow's next `.await`.
    let mut t = tester();
    let run = t.start(|c| c.locked(svc(), "k".try_into().unwrap(), 3));
    run.succeed(0);
    t.settle();
    assert!(run.is_pending());
    assert!(!t.contract().is_locked("k".into()));
    run.succeed(0);
    t.settle();
    assert!(run.is_done());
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
fn detached_calls_may_ask_for_any_plan_in_their_step() {
    for small in [true, false] {
        let mut t = tester();
        let run = t.start(|c| c.detach_either(svc(), small));
        assert_eq!(t.take_detached().len(), 1, "small: {small}");
        run.resolve(0, Ok(json!(3)));
        t.settle();
        assert_eq!(t.take_detached().len(), 3);
        assert_eq!(run.result::<u8>(), Some(1));
    }
}

#[test]
fn a_bare_panic_str_diverges() {
    let mut t = tester();
    let run = t.start(|c| c.bare_panic(svc(), true));
    run.resolve(0, Ok(json!(4)));
    t.settle();
    assert_eq!(run.result::<u64>(), Some(5));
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

#[test]
fn raw_results_skip_decoding() {
    let mut t = tester();
    let run = t.start(|c| c.raw_len(svc()));
    run.resolve_raw(0, near_flow::RawResult::Successful(vec![0xff; 10]));
    t.settle();
    assert_eq!(run.result::<u64>(), Some(10));
}

#[test]
fn contract_result_cap_applies() {
    // `#[flow(max_result_len = 64)]` on this impl block.
    let mut t = tester();
    let run = t.start(|c| c.raw_len(svc()));
    run.resolve_raw(0, near_flow::RawResult::Successful(vec![0; 65]));
    t.settle();
    assert_eq!(run.error().unwrap(), "the call committed but its result was too long (65 bytes)");
}

#[test]
fn borsh_results_and_per_call_caps() {
    let mut t = tester();
    let run = t.start(|c| c.borsh_snapshot(svc(), 8));
    assert_eq!(run.pending_calls()[0].method, "snapshot");
    run.resolve_raw(0, near_flow::RawResult::Successful(near_sdk::borsh::to_vec(&42u64).unwrap()));
    t.settle();
    assert_eq!(run.result::<u64>(), Some(42));

    // The per-call cap (4) wins over the contract's (64).
    let run = t.start(|c| c.borsh_snapshot(svc(), 4));
    run.resolve_raw(0, near_flow::RawResult::Successful(near_sdk::borsh::to_vec(&42u64).unwrap()));
    t.settle();
    assert_eq!(run.error().unwrap(), "unavailable");
}

#[test]
fn unit_results_decode_strictly() {
    let mut t = tester();
    // `put` returns nothing: empty and `null` decode to `()`.
    let run = t.start(|c| c.reserve(svc(), 1));
    run.resolve(0, Ok(near_sdk::serde_json::Value::Null));
    t.settle();
    assert!(run.is_pending(), "`null` is a committed `()`");
}

#[test]
fn tester_trace_shows_locations_and_values() {
    let mut t = tester();
    let run = t.start(|c| c.reserve(svc(), 5));
    run.succeed(0);
    t.settle();
    run.resolve(0, Ok(json!(7)));
    t.settle();
    let trace = t.trace();
    assert_eq!(trace.len(), 3, "{trace:#?}");
    assert!(trace[0].starts_with("reserve #0: started at near-flow/tests/lowering.rs:"), "{}", trace[0]);
    assert!(trace[0].contains("awaiting svc.near put({\"key\":\"k\",\"value\":5})"), "{}", trace[0]);
    assert!(
        trace[1].contains("step 1 at near-flow/tests/lowering.rs:") && trace[1].contains("committed"),
        "{}",
        trace[1]
    );
    assert!(trace[2].contains("committed 7 -> ok: tail at near-flow/tests/lowering.rs:"), "{}", trace[2]);
    assert!(trace[2].ends_with("returned 7"), "{}", trace[2]);
}

#[test]
fn branch_that_returns_early_joins_with_one_that_awaits() {
    let mut t = tester();
    let run = t.start(|c| c.await_or_return(svc(), true));
    run.resolve(0, Ok(json!(41)));
    t.settle();
    assert_eq!(run.result::<u64>(), Some(42));

    let run = t.start(|c| c.await_or_return(svc(), false));
    assert_eq!(run.error().unwrap(), "not going");
}

#[test]
#[should_panic(expected = "flow `no_await` was started where another flow runs; a receipt runs one flow")]
fn a_receipt_runs_one_flow() {
    tester().start(|c| c.nested(svc()));
}

#[test]
#[should_panic(expected = "`Locks::acquire` called outside flow code")]
fn acquire_outside_flow_code_panics() {
    tester().contract_mut().acquire_outside_flow();
}

/// After a tester receipt, code on the same thread runs in another.
#[test]
fn a_flow_called_after_a_tester_receipt_runs() {
    let mut t = tester();
    t.start(|c| c.no_await());
    let _ = t.contract_mut().no_await();
}

#[test]
fn a_nested_item_keeps_its_own_self() {
    let mut t = tester();
    let run = t.start(|c| c.nested_item(svc()));
    run.resolve(0, Ok(json!(3)));
    t.settle();
    assert_eq!(run.result::<u64>(), Some(6));
}

/// Outside the tester, a native test has no receipts: each entry method
/// call is its own, and only a flow started inside another is refused.
#[test]
fn outside_the_tester_each_flow_call_is_its_own_receipt() {
    testing_env!(VMContextBuilder::new().current_account_id("lab.near".parse().unwrap()).build());
    let mut lab = Lab::new();
    let _ = lab.no_await();
    let _ = lab.no_await();
    let nested = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(lab.nested(svc()))));
    let message = nested.unwrap_err().downcast::<String>().map(|m| *m).unwrap_or_default();
    assert!(message.contains("a receipt runs one flow"), "{message}");
    // The caught panic ended that receipt.
    let _ = lab.no_await();
}

/// A plain method two flows share may hold a step setting, and also be
/// called by a transaction: there it does nothing.
#[test]
fn a_step_gas_setting_outside_flow_code_does_nothing() {
    tester().contract_mut().reserve_outside_flow();
}

#[test]
fn panicking_step_releases_locks_it_took() {
    let mut t = tester();
    let run = t.start(|c| c.lock_then_panic(svc()));
    run.succeed(0);
    t.settle();
    assert!(run.error().unwrap().contains("after acquiring"));
    assert!(!t.contract().is_locked("p".into()));
}

fn lab_with_prepaid(gas: u64) -> FlowTester<Lab> {
    testing_env!(VMContextBuilder::new()
        .current_account_id("lab.near".parse().unwrap())
        .predecessor_account_id("user.near".parse().unwrap())
        .prepaid_gas(near_sdk::Gas::from_gas(gas))
        .build());
    FlowTester::new(Lab::new())
}

/// Everything but the arguments of step 0's call: those are charged when
/// it's scheduled, at what it sends. The second call's, built in a later
/// receipt, are charged at their cap (a `String` key, 64 KiB).
const BEFORE_STEP_0: u64 = 91_754_064_441_317;

#[test]
#[should_panic(
    expected = "needs at least 91.8 Tgas of prepaid gas (91754064441317 gas), up to 116.7 Tgas (116665673117669 gas)"
)]
fn underfunded_flow_fails_before_step_zero() {
    lab_with_prepaid(near_sdk::Gas::from_tgas(20).as_gas()).start(|c| c.sum_two(svc()));
}

/// Step 0's call sends `{"key":"a"}`, 11 bytes: 4.2 Ggas more, checked as
/// the call is scheduled. A panic there reverts the entry's receipt, so the
/// flow still fails before anything commits.
#[test]
#[should_panic(expected = "(91758245772119 gas), got 91.8 Tgas")]
fn step_0s_arguments_are_checked_as_sent() {
    lab_with_prepaid(BEFORE_STEP_0 + 1_000_000_000).start(|c| c.sum_two(svc()));
}

#[test]
fn a_budget_with_step_0s_arguments_as_sent_is_enough() {
    let mut t = lab_with_prepaid(BEFORE_STEP_0 + 5_000_000_000);
    assert!(t.start(|c| c.sum_two(svc())).is_pending());
}

#[test]
#[should_panic(
    expected = "needs at least 101.9 Tgas of prepaid gas (101900757756117 gas), up to 126.8 Tgas (126812366432469 gas)"
)]
fn the_budget_covers_reloading_the_state_with_headroom() {
    // 91.8 Tgas, plus a load of 14,000 bytes (11,200 and 25%) at 702.2 Mgas
    // a byte, as only the entry loads the state (neither resume uses
    // `self`), and each of the three receipts reading its 11,200-byte length
    // at 9.4 Mgas a byte.
    testing_env!(VMContextBuilder::new()
        .current_account_id("lab.near".parse().unwrap())
        .predecessor_account_id("user.near".parse().unwrap())
        .prepaid_gas(near_sdk::Gas::from_tgas(20))
        .build());
    let mut t = FlowTester::new(Lab::new());
    near_sdk::env::storage_write(b"STATE", &[0; 11_200]);
    t.start(|c| c.sum_two(svc()));
}

#[test]
fn gas_settings_reserve_gas_for_calls() {
    let mut t = tester();
    let run = t.start(|c| c.reserved(svc()));
    let static_gas: Vec<u64> = run.pending_calls().iter().map(|c| c.static_gas).collect();
    // Not yet profiled: each goes out with its setting as written (ADR 0007).
    assert_eq!(static_gas, vec![Gas::from_tgas(30).as_gas(), Gas::from_tgas(4).as_gas()]);
    assert_eq!(t.take_detached()[0].static_gas, Gas::from_tgas(7).as_gas());
}

/// A setting built in a helper is a setting like any other: profiling
/// records it, and unprofiled it applies as written.
#[test]
fn a_gas_setting_in_a_helper_applies() {
    let mut t = tester();
    let run = t.start(|c| c.hidden_gas(svc()));
    assert_eq!(run.pending_calls()[0].static_gas, Gas::from_tgas(200).as_gas());
}

fn at_block(height: u64) {
    testing_env!(VMContextBuilder::new()
        .current_account_id("lab.near".parse().unwrap())
        .predecessor_account_id("user.near".parse().unwrap())
        .block_height(height)
        .build());
}

#[test]
fn flows_are_recorded_while_in_flight() {
    use near_flow::drain;
    let mut t = tester();
    let run = t.start(|c| c.sum_two(svc()));
    let records = drain::in_flight();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].flow, "sum_two");
    run.resolve(0, Ok(json!(1)));
    t.settle();
    assert_eq!(drain::in_flight().len(), 1, "still waiting for the second call");
    run.resolve(0, Ok(json!(1)));
    t.settle();
    assert!(run.is_done());
    assert!(drain::in_flight().is_empty());

    // A flow that ends in step 0 is never in flight.
    t.start(|c| c.fire(svc()));
    assert!(drain::in_flight().is_empty());
}

/// Flows end in any order: each leaves the others listed.
#[test]
fn flows_in_flight_end_in_any_order() {
    use near_flow::drain;
    let mut t = tester();
    let runs: Vec<_> = (0..4).map(|_| t.start(|c| c.ladder(svc(), 1))).collect();
    let ids = || drain::in_flight().iter().map(|r| r.id).collect::<Vec<_>>();
    let all = ids();
    assert_eq!(all.len(), 4);
    // Listed newest first. End the middle, the newest, the oldest, the last.
    for (n, i) in [1, 3, 0, 2].into_iter().enumerate() {
        runs[i].succeed(0);
        t.settle();
        assert!(runs[i].is_done());
        let left = ids();
        assert_eq!(left.len(), 3 - n, "{left:?}");
        assert!(!left.contains(&all[3 - i]), "{left:?}");
    }
}

#[test]
fn a_drain_rejects_new_flows_and_lets_running_ones_finish() {
    use near_flow::drain;
    let mut t = tester();
    let run = t.start(|c| c.locked(svc(), "k".try_into().unwrap(), 0));
    drain::start();
    let refused = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        t.interleave(|c| c.locked(svc(), "other".try_into().unwrap(), 0));
    }));
    let message = refused.unwrap_err().downcast::<String>().map(|m| *m).unwrap_or_default();
    assert!(message.contains("not starting flow `locked`: the contract is draining flows"), "{message}");
    assert!(t.contract().log().is_empty(), "methods that aren't flows still work");
    assert!(!drain::is_complete(drain::DEFAULT_STALE_AFTER_BLOCKS));

    run.succeed(0);
    t.settle();
    assert!(run.is_done());
    assert!(drain::is_complete(drain::DEFAULT_STALE_AFTER_BLOCKS));

    drain::stop();
    let run = t.start(|c| c.locked(svc(), "k".try_into().unwrap(), 0));
    assert!(run.is_pending());
}

#[test]
fn stuck_flows_age_out_and_can_be_abandoned() {
    use near_flow::drain::{self, AbandonError};
    let mut t = tester();
    let run = t.start(|c| c.locked(svc(), "k".try_into().unwrap(), 0));
    let id = drain::in_flight()[0].id;
    assert!(matches!(drain::abandon(id, 500), Err(AbandonError::StillProgressing(_))));
    assert!(drain::stuck(500).is_empty());

    at_block(500);
    assert_eq!(drain::stuck(500).len(), 1);
    assert!(drain::is_complete(500), "a stuck flow doesn't hold up a drain");
    assert!(t.contract().is_locked("k".into()));
    assert_eq!(drain::abandon(id, 500).unwrap().flow, "locked");
    assert!(!t.contract().is_locked("k".into()), "abandoning releases the flow's locks");
    assert!(drain::in_flight().is_empty());
    assert_eq!(drain::abandon(id, 500), Err(AbandonError::NotFound));

    // Its late receipt can't continue it.
    run.succeed(0);
    t.settle();
    assert!(run.error().unwrap().contains("was abandoned"), "{:?}", run.error());
}

/// Why `drain::assert_drained()` refuses, or `None` if it lets the upgrade
/// through.
fn upgrade_refused() -> Option<String> {
    let err = std::panic::catch_unwind(near_flow::drain::assert_drained).err()?;
    Some(
        err.downcast_ref::<String>()
            .cloned()
            .or_else(|| err.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default(),
    )
}

#[test]
fn assert_drained_needs_a_drain_with_nothing_in_flight() {
    use near_flow::drain;
    let mut t = tester();
    let refused = upgrade_refused().unwrap();
    assert!(refused.contains("no drain is in progress"), "{refused}");

    let _run = t.start(|c| c.locked(svc(), "k".try_into().unwrap(), 0));
    let id = drain::in_flight()[0].id;
    let refused = upgrade_refused().unwrap();
    assert!(refused.contains("no drain is in progress"), "a drain comes first: {refused}");
    drain::start();
    let refused = upgrade_refused().unwrap();
    assert!(
        refused.contains(&format!("{id} (`locked`, last step at block")),
        "the flow is listed: {refused}"
    );

    at_block(500);
    assert!(drain::is_complete(500));
    let refused = upgrade_refused().unwrap();
    assert!(refused.contains("still in flight"), "a stuck flow must be abandoned first: {refused}");
    drain::abandon(id, 500).unwrap();
    assert_eq!(upgrade_refused(), None);
}

/// `assert_drained` runs in new code on records old code wrote: one it can't
/// decode still refuses the upgrade.
#[test]
fn assert_drained_refuses_records_it_cannot_read() {
    use near_flow::drain;
    let mut t = tester();
    let _run = t.start(|c| c.locked(svc(), "k".try_into().unwrap(), 0));
    let id = drain::in_flight()[0].id;
    drain::start();
    // The record's key, as near-flow writes it; bytes no `InFlight` decodes from.
    let key = [b"__nf:flow:".as_slice(), &id.to_le_bytes()].concat();
    near_sdk::env::storage_write(&key, &[0xff]);
    assert!(drain::in_flight().is_empty(), "the record no longer decodes");
    let refused = upgrade_refused().unwrap();
    assert!(refused.contains("records this code can't read"), "{refused}");
}

#[test]
fn a_continuation_written_by_other_code_is_refused() {
    let mut t = tester();
    let run = t.start(|c| c.sum_two(svc()));
    run.continue_on_other_code();
    run.resolve(0, Ok(json!(1)));
    t.settle();
    let error = run.error().unwrap();
    assert!(error.contains("panicked"), "the resume refuses to run: {error}");
    assert!(t.trace().iter().any(|l| l.contains("it was started by other code")), "{:?}", t.trace());
}

#[test]
#[should_panic(expected = "the run is not waiting for calls")]
fn only_a_pending_run_can_continue_on_other_code() {
    let mut t = tester();
    let run = t.start(|c| c.sum_two(svc()));
    run.resolve(0, Ok(json!(2)));
    t.settle();
    run.resolve(0, Ok(json!(40)));
    t.settle();
    run.continue_on_other_code();
}

#[test]
fn what_an_await_carries_sets_its_layout() {
    use near_flow::__private::bound::CarriedTypes;
    let a = <(u64, (u128, ())) as CarriedTypes>::LAYOUT;
    let b = <(u128, (u64, ())) as CarriedTypes>::LAYOUT;
    assert_ne!(a, b, "the order of carried locals counts");
    assert_ne!(a, <(u64, ()) as CarriedTypes>::LAYOUT, "so does their number");
}
