//! Off-chain, deterministic driver for flows.
//!
//! Flows are explicit state machines, so tests can run them step by step with
//! full control over call results, interleaved transactions and panics.

use std::any::Any;
use std::cell::{Cell, Ref, RefCell, RefMut};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;

use borsh::{BorshDeserialize, BorshSerialize};
use near_sdk::mock::MockAction;
use near_sdk::{AccountId, Promise, PromiseOrValue};

use crate::__private::{Continuation, FlowHandle, FlowMeta, Outcome, RawResult, StepResult};
use crate::call::Pending;
use crate::{Reverted, Unreadable};

/// One function call a flow scheduled, as recorded by near-sdk's mocked
/// blockchain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallInfo {
    /// The account called.
    pub receiver_id: AccountId,
    /// The method called.
    pub method: String,
    /// The call's arguments, as sent.
    pub args: Vec<u8>,
    /// Attached deposit in yoctoNEAR.
    pub deposit: u128,
    /// Static gas in gas units.
    pub static_gas: u64,
    /// NEP-264 weight for unused gas.
    pub gas_weight: u64,
}

impl CallInfo {
    /// Arguments decoded as JSON, for assertions.
    pub fn args_json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.args).unwrap_or(serde_json::Value::Null)
    }
}

struct Started {
    handle: Box<dyn Any>,
    flow: &'static str,
    state: RunState,
    /// The trace line for step 0.
    line: String,
}

fn shorten(bytes: &[u8]) -> String {
    let s = String::from_utf8_lossy(bytes);
    if s.chars().count() > 120 {
        format!("{}...", s.chars().take(117).collect::<String>())
    } else {
        s.into_owned()
    }
}

fn describe_calls(calls: &[CallInfo]) -> String {
    let calls: Vec<String> =
        calls.iter().map(|c| format!("{} {}({})", c.receiver_id, c.method, shorten(&c.args))).collect();
    format!("awaiting {}", calls.join(", "))
}

/// The trace text for how a step ended.
fn describe_end(meta: &FlowMeta, state: &RunState, exit: u16) -> String {
    match state {
        RunState::Pending { calls, .. } | RunState::Finished(RunOutcome::Pending { calls }) => {
            describe_calls(calls)
        }
        RunState::Finished(RunOutcome::Done(v)) => {
            format!("ok: {}, returned {}", meta.exit(exit), shorten(v))
        }
        RunState::Finished(RunOutcome::Failed(m)) => format!("failed: {}: {m}", meta.exit(exit)),
        RunState::Finished(RunOutcome::Forwarded(c)) => {
            format!("forwarded: {}, to {} {}({})", meta.exit(exit), c.receiver_id, c.method, shorten(&c.args))
        }
    }
}

fn describe_results(results: &[RawResult]) -> String {
    let parts: Vec<String> = results
        .iter()
        .map(|r| match r {
            RawResult::Successful(b) => format!("committed {}", shorten(b)),
            RawResult::Failed => "reverted".to_owned(),
            RawResult::TooLong(n) => format!("too long ({n} bytes)"),
        })
        .collect();
    parts.join("; ")
}

thread_local! {
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
    // The flow the simulated receipt started: a receipt runs at most one.
    static RECORDING: RefCell<Option<Started>> = const { RefCell::new(None) };
    static DETACHED: RefCell<Vec<CallInfo>> = const { RefCell::new(Vec::new()) };
    static NOTES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// Adds `line` to the trace line of the step that is running.
pub(crate) fn note(line: String) {
    NOTES.with(|n| n.borrow_mut().push(line));
}

fn take_notes() -> String {
    NOTES.with(|n| n.borrow_mut().drain(..).map(|l| format!("; {l}")).collect())
}

/// Whether a `FlowTester` is driving the current call: the runtime then
/// records calls instead of chaining resume and finalize receipts.
pub(crate) fn active() -> bool {
    ACTIVE.with(Cell::get)
}

struct Activate(bool);
impl Activate {
    /// Starts a simulated receipt.
    fn new() -> Self {
        crate::__private::new_receipt();
        Activate(ACTIVE.with(|a| a.replace(true)))
    }
}
impl Drop for Activate {
    /// Ends the simulated receipt: what follows on this thread is another.
    fn drop(&mut self) {
        crate::__private::new_receipt();
        ACTIVE.with(|a| a.set(self.0));
    }
}

/// Builds `p` in the mocked blockchain and reads back the call it made (the
/// last receipt it created: the one whose result is awaited).
fn capture(p: Promise) -> CallInfo {
    let before = near_sdk::test_utils::get_created_receipts().len();
    drop(p);
    let receipts = near_sdk::test_utils::get_created_receipts();
    let receipt = receipts[before..].last().expect("near-flow: the awaited promise created no receipt");
    let mut info = CallInfo {
        receiver_id: receipt.receiver_id.clone(),
        method: String::new(),
        args: Vec::new(),
        deposit: 0,
        static_gas: 0,
        gas_weight: 0,
    };
    for action in &receipt.actions {
        if let MockAction::FunctionCallWeight {
            method_name,
            args,
            attached_deposit,
            prepaid_gas,
            gas_weight,
            ..
        } = action
        {
            info.method = String::from_utf8_lossy(method_name).into_owned();
            info.args = args.clone();
            info.deposit = attached_deposit.as_yoctonear();
            info.static_gas = prepaid_gas.as_gas();
            info.gas_weight = gas_weight.0;
        }
    }
    info
}

/// As `schedule_step` builds them on chain: with the gas reserved for them,
/// panicking for a setting above it that `#[flow]` didn't see.
fn capture_all(meta: &FlowMeta, next: &Continuation, calls: Vec<Pending>) -> Vec<CallInfo> {
    calls.into_iter().enumerate().map(|(i, p)| capture(p.build_in(meta.planned_call(next, i)))).collect()
}

pub(crate) fn record_start<C: 'static, T: serde::Serialize>(
    handle: FlowHandle<C>,
    outcome: Outcome<T>,
) -> PromiseOrValue<T> {
    let (state, ret, exit) = match outcome {
        Outcome::Done(v, exit) => {
            let bytes = serde_json::to_vec(&v).expect("serialize result");
            (RunState::Finished(RunOutcome::Done(bytes)), Some(v), exit)
        }
        Outcome::Fail(m, exit) => (RunState::Finished(RunOutcome::Failed(m)), None, exit),
        Outcome::Await { calls, next, .. } => {
            let calls = capture_all(handle.meta, &next, calls);
            let results = vec![None; calls.len()];
            (RunState::Pending { calls, next, results }, None, 0)
        }
        Outcome::Forward(p, exit) => {
            let forward = handle.meta.planned_forward(0);
            (RunState::Finished(RunOutcome::Forwarded(capture(p.build_in(forward)))), None, exit)
        }
    };
    let mut line = format!("started at {}, {}", handle.meta.entry, describe_end(handle.meta, &state, exit));
    line.push_str(&take_notes());
    if matches!(state, RunState::Finished(RunOutcome::Failed(_))) {
        line.push_str(" (step 0: the transaction reverts)");
    }
    let failed = matches!(state, RunState::Finished(RunOutcome::Failed(_)));
    let message = match &state {
        RunState::Finished(RunOutcome::Failed(m)) => m.clone(),
        _ => String::new(),
    };
    RECORDING.with(|r| {
        *r.borrow_mut() = Some(Started { handle: Box::new(handle), flow: handle.meta.name, state, line })
    });
    if failed {
        // `Err` in step 0 reverts the transaction.
        near_sdk::env::panic_str(&message);
    }
    match ret {
        Some(v) => PromiseOrValue::Value(v),
        None => PromiseOrValue::Promise(Promise::new(near_sdk::env::current_account_id())),
    }
}

pub(crate) fn record_detached(p: Promise) {
    let info = capture(p);
    DETACHED.with(|v| v.borrow_mut().push(info));
}

/// Where a flow run stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunOutcome {
    /// Waiting for the results of these calls.
    Pending {
        /// The calls, in the order the step made them.
        calls: Vec<CallInfo>,
    },
    /// Finished; the JSON value the caller receives.
    Done(Vec<u8>),
    /// Failed: the flow returned `Err`, or a step panicked.
    Failed(String),
    /// Ended with a tail call; the caller receives this call's result.
    Forwarded(CallInfo),
}

struct Run<C> {
    flow: &'static str,
    handle: FlowHandle<C>,
    state: RunState,
    /// What its entry planned the budget to be.
    budget: Option<crate::budget::Budget>,
}

enum RunState {
    Pending { calls: Vec<CallInfo>, next: Continuation, results: Vec<Option<RawResult>> },
    Finished(RunOutcome),
}

struct Inner<C> {
    contract: C,
    runs: Vec<Run<C>>,
    panic_next_step: bool,
    steps_run: usize,
    trace: Vec<String>,
}

/// Drives flows of contract `C` off-chain.
///
/// With the `withdraw` flow from the [crate docs](crate), and `user` holding
/// 100 of `tok`:
///
/// ```
/// # use std::collections::BTreeMap;
/// # use near_flow::prelude::*;
/// # use near_flow::FlowTester;
/// # use near_sdk::{env, json_types::U128, near, test_utils::VMContextBuilder, testing_env, AccountId};
/// # #[near_flow::ext(ext_ft)]
/// # pub trait FungibleToken {
/// #     fn ft_transfer(&mut self, receiver_id: AccountId, amount: U128, memo: Option<BoundedString<256>>);
/// # }
/// # #[near(contract_state)]
/// # #[derive(Default)]
/// # pub struct Exchange { balances: BTreeMap<(AccountId, AccountId), u128> }
/// # #[near(serializers = [json])]
/// # #[derive(Debug)]
/// # pub enum WithdrawError { InsufficientBalance, TransferFailed }
/// # impl Exchange {
/// #     fn debit(&mut self, user: &AccountId, token: &AccountId, amount: u128) -> Result<(), WithdrawError> {
/// #         let balance = self.balances.entry((user.clone(), token.clone())).or_default();
/// #         *balance = balance.checked_sub(amount).ok_or(WithdrawError::InsufficientBalance)?;
/// #         Ok(())
/// #     }
/// #     fn credit(&mut self, user: &AccountId, token: &AccountId, amount: u128) {
/// #         *self.balances.entry((user.clone(), token.clone())).or_default() += amount;
/// #     }
/// #     fn balance_of(&self, user: &AccountId, token: &AccountId) -> u128 {
/// #         self.balances.get(&(user.clone(), token.clone())).copied().unwrap_or(0)
/// #     }
/// # }
/// # #[near_flow::flow]
/// # #[near]
/// # impl Exchange {
/// #     pub async fn withdraw(&mut self, token: AccountId, amount: U128) -> Result<U128, WithdrawError> {
/// #         let user = env::predecessor_account_id();
/// #         self.debit(&user, &token, amount.0)?;
/// #         let Ok(_) = ext_ft::ext_awaitable(token.clone()).ft_transfer(user.clone(), amount, None).deposit(ONE_YOCTO).await
/// #         else {
/// #             self.credit(&user, &token, amount.0);
/// #             return Err(WithdrawError::TransferFailed);
/// #         };
/// #         Ok(amount)
/// #     }
/// # }
/// # fn main() {
/// # let user: AccountId = "alice.near".parse().unwrap();
/// # let tok: AccountId = "token.near".parse().unwrap();
/// # testing_env!(VMContextBuilder::new()
/// #     .current_account_id("exchange.near".parse().unwrap())
/// #     .predecessor_account_id(user.clone())
/// #     .build());
/// # let mut contract = Exchange::default();
/// # contract.credit(&user, &tok, 100);
/// let mut t = FlowTester::new(contract);
/// let run = t.start(|c| c.withdraw(tok.clone(), U128(100)));
/// t.interleave(|c| c.withdraw(tok.clone(), U128(100)));   // a concurrent transaction
/// run.revert(0);
/// t.settle();
/// assert_eq!(t.contract().balance_of(&user, &tok), 100);  // the else branch refunded the user
///
/// let run = t.start(|c| c.withdraw(tok.clone(), U128(100)));
/// run.succeed(0);
/// t.panic_next_step();                                   // a bug after a successful transfer
/// t.settle();
/// assert_eq!(t.contract().balance_of(&user, &tok), 0);    // the debit stands: no double refund
/// # }
/// ```
///
/// Each step runs on the in-memory contract, and storage goes to near-sdk's
/// mocked blockchain, so set up `testing_env!` as for any unit test. When a
/// step panics (really, or via [`FlowTester::panic_next_step`]) its changes to
/// the contract struct are reverted and the
/// run fails, just as on chain. A flow that returns `Err` in step 0 reverts
/// the contract struct too. Changes made directly to mocked storage (for
/// example through near-sdk collections) are *not* rolled back by the tester.
pub struct FlowTester<C> {
    inner: Rc<RefCell<Inner<C>>>,
}

/// A handle to one flow run inside a [`FlowTester`].
pub struct FlowRun<C> {
    inner: Rc<RefCell<Inner<C>>>,
    id: usize,
}

impl<C> Clone for FlowRun<C> {
    fn clone(&self) -> Self {
        FlowRun { inner: Rc::clone(&self.inner), id: self.id }
    }
}

impl<C: BorshSerialize + BorshDeserialize + 'static> FlowTester<C> {
    /// A tester for flows of `contract`.
    pub fn new(contract: C) -> Self {
        FlowTester {
            inner: Rc::new(RefCell::new(Inner {
                contract,
                runs: Vec::new(),
                panic_next_step: false,
                steps_run: 0,
                trace: Vec::new(),
            })),
        }
    }

    fn record<R>(&mut self, f: impl FnOnce(&mut C) -> R) -> (Option<R>, Option<FlowRun<C>>) {
        let _active = Activate::new();
        RECORDING.with(|r| r.borrow_mut().take());
        crate::budget::take_last();
        let out = {
            let mut inner = self.inner.borrow_mut();
            let snapshot = borsh::to_vec(&inner.contract).expect("near-flow: contract state must serialize");
            match catch_unwind(AssertUnwindSafe(|| f(&mut inner.contract))) {
                Ok(out) => Some(out),
                Err(p) => {
                    // A flow that returned `Err` in step 0 reverts its
                    // transaction: restore the contract and report the run as
                    // failed. Any other panic propagates.
                    let failed_start = RECORDING.with(|r| {
                        r.borrow()
                            .as_ref()
                            .is_some_and(|s| matches!(s.state, RunState::Finished(RunOutcome::Failed(_))))
                    });
                    if !failed_start {
                        std::panic::resume_unwind(p);
                    }
                    inner.contract =
                        C::try_from_slice(&snapshot).expect("near-flow: contract state must deserialize");
                    None
                }
            }
        };
        let started = RECORDING.with(|r| r.borrow_mut().take());
        let run = started.map(|s| {
            let handle = *s
                .handle
                .downcast::<FlowHandle<C>>()
                .expect("near-flow: a flow of another contract type was started inside the tester");
            let mut inner = self.inner.borrow_mut();
            let budget = crate::budget::take_last();
            inner.runs.push(Run { flow: s.flow, handle, state: s.state, budget });
            let id = inner.runs.len() - 1;
            inner.trace.push(format!("{} #{id}: {}", s.flow, s.line));
            FlowRun { inner: Rc::clone(&self.inner), id }
        });
        (out, run)
    }

    /// Runs `f` (a transaction that starts a flow, typically by calling its
    /// entry method) and returns a handle to that flow.
    pub fn start<R>(&mut self, f: impl FnOnce(&mut C) -> R) -> FlowRun<C> {
        self.record(f).1.expect("near-flow: `start` expected the closure to start a flow")
    }

    /// Runs `f` as another transaction between steps. The flow it starts, if
    /// any (a receipt runs at most one), is tracked and returned. The value is
    /// `None` if the transaction reverted because the flow returned `Err` in
    /// step 0.
    pub fn interleave<R>(&mut self, f: impl FnOnce(&mut C) -> R) -> (Option<R>, Option<FlowRun<C>>) {
        self.record(f)
    }

    /// The next step to run panics: its changes revert and the run fails.
    pub fn panic_next_step(&mut self) {
        self.inner.borrow_mut().panic_next_step = true;
    }

    /// Runs every run whose calls are all resolved, until none is.
    /// Returns the number of steps executed.
    pub fn settle(&mut self) -> usize {
        let mut n = 0;
        loop {
            let ready = {
                let inner = self.inner.borrow();
                inner.runs.iter().position(|r| match &r.state {
                    RunState::Pending { results, .. } => results.iter().all(Option::is_some),
                    RunState::Finished(_) => false,
                })
            };
            match ready {
                Some(id) => {
                    step_run(&self.inner, id);
                    n += 1;
                }
                None => return n,
            }
        }
    }

    /// The contract, as the flows' steps left it.
    pub fn contract(&self) -> Ref<'_, C> {
        Ref::map(self.inner.borrow(), |i| &i.contract)
    }

    /// The contract, to change between steps.
    pub fn contract_mut(&mut self) -> RefMut<'_, C> {
        RefMut::map(self.inner.borrow_mut(), |i| &mut i.contract)
    }

    /// A copy of the contract, as the flows' steps left it.
    pub fn into_contract(self) -> C
    where
        C: Clone,
    {
        self.inner.borrow().contract.clone()
    }

    /// The full off-chain trace so far: one line per step of every run, with
    /// call arguments, results and return values (which the on-chain `trace`
    /// feature deliberately leaves out).
    pub fn trace(&self) -> Vec<String> {
        self.inner.borrow().trace.clone()
    }

    /// Prints [`FlowTester::trace`] to stderr (shown for failing tests).
    pub fn print_trace(&self) {
        for line in self.trace() {
            eprintln!("{line}");
        }
    }

    /// Total number of resume steps run so far.
    pub fn steps_run(&self) -> usize {
        self.inner.borrow().steps_run
    }

    /// Calls detached (fire-and-forget) since the last call to this method.
    pub fn take_detached(&mut self) -> Vec<CallInfo> {
        DETACHED.with(|v| std::mem::take(&mut *v.borrow_mut()))
    }
}

fn state_from_result(meta: &FlowMeta, step: u16, result: StepResult) -> (RunState, u16) {
    match result {
        StepResult::Await { calls, next, .. } => {
            let calls = capture_all(meta, &next, calls);
            let results = vec![None; calls.len()];
            (RunState::Pending { calls, next, results }, 0)
        }
        StepResult::Forward(p, exit) => {
            (RunState::Finished(RunOutcome::Forwarded(capture(p.build_in(meta.planned_forward(step))))), exit)
        }
        StepResult::Done(v, exit) => (RunState::Finished(RunOutcome::Done(v)), exit),
        StepResult::Fail(m, exit) => (RunState::Finished(RunOutcome::Failed(m)), exit),
    }
}

fn panic_message(p: &(dyn Any + Send)) -> String {
    if let Some(s) = p.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else {
        "panic".to_owned()
    }
}

fn step_run<C: BorshSerialize + BorshDeserialize>(inner: &Rc<RefCell<Inner<C>>>, id: usize) {
    let mut guard = inner.borrow_mut();
    let inner = &mut *guard;
    inner.steps_run += 1;
    let run = &mut inner.runs[id];
    let (next, results) =
        match std::mem::replace(&mut run.state, RunState::Finished(RunOutcome::Failed(String::new()))) {
            RunState::Pending { next, results, .. } => {
                // As `read_results` does on chain: apply each call's length cap.
                let results = results
                    .into_iter()
                    .map(Option::unwrap)
                    .enumerate()
                    .map(|(i, r)| match r {
                        RawResult::Successful(b)
                            if next.caps.get(i).is_some_and(|&cap| b.len() > cap as usize) =>
                        {
                            RawResult::TooLong(b.len())
                        }
                        other => other,
                    })
                    .collect::<Vec<_>>();
                (next, results)
            }
            RunState::Finished(o) => {
                run.state = RunState::Finished(o);
                return;
            }
        };
    let handle = run.handle;
    let flow = run.flow;
    let step = next.step;
    let mut line = format!(
        "{flow} #{id}: step {step} at {}, {}",
        handle.meta.steps.get(step as usize).copied().unwrap_or(""),
        describe_results(&results)
    );

    let simulated_panic = std::mem::take(&mut inner.panic_next_step);
    let failure = if simulated_panic {
        Some("simulated panic".to_owned())
    } else {
        let snapshot = borsh::to_vec(&inner.contract).expect("near-flow: contract state must serialize");
        let _active = Activate::new();
        let res = catch_unwind(AssertUnwindSafe(|| {
            (handle.resume)(
                &mut crate::__private::State::Borrowed(&mut inner.contract),
                next.clone(),
                results,
            )
        }));
        match res {
            Ok(result) => {
                let (state, exit) = state_from_result(handle.meta, step, result);
                line.push_str(&format!(" -> {}", describe_end(handle.meta, &state, exit)));
                inner.runs[id].state = state;
                None
            }
            Err(p) => {
                inner.contract =
                    C::try_from_slice(&snapshot).expect("near-flow: contract state must deserialize");
                Some(panic_message(&*p))
            }
        }
    };

    line.push_str(&take_notes());
    if let Some(reason) = &failure {
        line.push_str(&format!(" -> panicked: {reason}"));
    }
    inner.trace.push(line);
    if let Some(reason) = failure {
        // As the finalizer does on chain: end the flow.
        crate::drain::end_flow(next.flow);
        inner.runs[id].state = RunState::Finished(RunOutcome::Failed(format!(
            "near-flow: flow `{flow}` failed: step {step} panicked: {reason}"
        )));
    }
}

impl<C: BorshSerialize + BorshDeserialize> FlowRun<C> {
    fn with_pending<R>(&self, f: impl FnOnce(&[CallInfo], &mut Vec<Option<RawResult>>) -> R) -> R {
        let mut inner = self.inner.borrow_mut();
        match &mut inner.runs[self.id].state {
            RunState::Pending { calls, results, .. } => f(calls, results),
            RunState::Finished(o) => panic!("near-flow: the run is not waiting for calls ({o:?})"),
        }
    }

    /// Supplies the result of pending call `index` (0-based, in `join!`
    /// order): `Ok(value)` is the callee's JSON return value, `Err(Reverted)`
    /// a reverted receipt.
    pub fn resolve(&self, index: usize, result: Result<serde_json::Value, Reverted>) {
        let raw = match result {
            Ok(v) => RawResult::Successful(serde_json::to_vec(&v).unwrap()),
            Err(Reverted) => RawResult::Failed,
        };
        self.resolve_raw(index, raw);
    }

    /// Call `index` committed but its result is unreadable.
    pub fn resolve_unreadable(&self, index: usize, unreadable: Unreadable) {
        let raw = match unreadable {
            // Not JSON, nor UTF-8; use `resolve_raw` for a Borsh result.
            Unreadable::Undecodable { len } => RawResult::Successful(vec![0xff; len.max(1)]),
            Unreadable::TooLong(n) => RawResult::TooLong(n),
        };
        self.resolve_raw(index, raw);
    }

    /// Call `index` committed and returned nothing (like `ft_transfer`).
    pub fn succeed(&self, index: usize) {
        self.resolve_raw(index, RawResult::Successful(Vec::new()));
    }

    /// Call `index` reverted.
    pub fn revert(&self, index: usize) {
        self.resolve_raw(index, RawResult::Failed);
    }

    /// Call `index` returned `raw`, as near-sdk hands a result to a callback.
    pub fn resolve_raw(&self, index: usize, raw: RawResult) {
        self.with_pending(|calls, results| {
            assert!(
                index < calls.len(),
                "near-flow: the run has {} pending calls, not {}",
                calls.len(),
                index + 1
            );
            results[index] = Some(raw);
        });
    }

    /// Makes the pending continuation look written by other code, as after an
    /// upgrade that didn't drain the flow first: its next step refuses to run.
    pub fn continue_on_other_code(&self) {
        let mut inner = self.inner.borrow_mut();
        match &mut inner.runs[self.id].state {
            RunState::Pending { next, .. } => next.schema[0] ^= 1,
            RunState::Finished(o) => panic!("near-flow: the run is not waiting for calls ({o:?})"),
        }
    }

    /// Runs this flow's next step now (all its calls must be resolved).
    pub fn step(&self) {
        let ready = self.with_pending(|_, results| results.iter().all(Option::is_some));
        assert!(ready, "near-flow: not every pending call of this run is resolved");
        step_run(&self.inner, self.id);
    }

    /// Calls the run is waiting on (empty when finished).
    pub fn pending_calls(&self) -> Vec<CallInfo> {
        match &self.inner.borrow().runs[self.id].state {
            RunState::Pending { calls, .. } => calls.clone(),
            RunState::Finished(_) => Vec::new(),
        }
    }

    /// Where the run stands.
    pub fn outcome(&self) -> RunOutcome {
        match &self.inner.borrow().runs[self.id].state {
            RunState::Pending { calls, .. } => RunOutcome::Pending { calls: calls.clone() },
            RunState::Finished(o) => o.clone(),
        }
    }

    /// The step the run will resume at, while pending.
    pub fn next_step(&self) -> Option<u16> {
        match &self.inner.borrow().runs[self.id].state {
            RunState::Pending { next, .. } => Some(next.step),
            RunState::Finished(_) => None,
        }
    }

    /// The static gas reserved for the resume step, while pending: the step
    /// and the most expensive path after it.
    pub fn resume_gas(&self) -> Option<u64> {
        match &self.inner.borrow().runs[self.id].state {
            RunState::Pending { next, .. } => Some(next.reserve),
            RunState::Finished(_) => None,
        }
    }

    /// The run is waiting for calls.
    pub fn is_pending(&self) -> bool {
        matches!(self.outcome(), RunOutcome::Pending { .. })
    }

    /// The run finished with a value.
    pub fn is_done(&self) -> bool {
        matches!(self.outcome(), RunOutcome::Done(_))
    }

    /// The run failed.
    pub fn is_failed(&self) -> bool {
        matches!(self.outcome(), RunOutcome::Failed(_))
    }

    /// What the budget its entry checked is made of
    /// ([`near_flow::budget`](crate::budget)): print it to see which receipts,
    /// calls, fees and sizes a flow's prepaid gas pays for.
    pub fn budget(&self) -> crate::budget::Budget {
        self.inner.borrow().runs[self.id].budget.clone().expect("near-flow: every entry records its budget")
    }

    /// The flow's return value, if it finished successfully.
    pub fn result<T: serde::de::DeserializeOwned>(&self) -> Option<T> {
        match self.outcome() {
            RunOutcome::Done(v) => {
                Some(serde_json::from_slice(&v).expect("near-flow: result does not decode"))
            }
            _ => None,
        }
    }

    /// The failure message, if the flow failed.
    pub fn error(&self) -> Option<String> {
        match self.outcome() {
            RunOutcome::Failed(m) => Some(m),
            _ => None,
        }
    }
}
