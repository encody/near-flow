//! Support code for `#[near_flow::flows]`. Not a stable API.

use std::cell::Cell;
use std::convert::Infallible;
use std::marker::PhantomData;
use std::ops::ControlFlow;

use borsh::{BorshDeserialize, BorshSchema, BorshSerialize};
use near_sdk::{env, GasWeight, NearToken, Promise, PromiseError, PromiseOrValue};

pub use borsh;
pub use near_sdk;
pub use serde;
pub use serde_json;

use crate::call::{Awaitable, Forwarded, Pending};
use crate::config;

/// A suspended flow: which step to run next and the locals that live across
/// the `.await`, one Borsh blob each.
#[derive(BorshSerialize, BorshDeserialize, BorshSchema, Clone, Debug, Default, PartialEq, Eq)]
pub struct Continuation {
    /// The flow's id, or 0 if it has none yet (one is allocated when the
    /// flow first acquires a lock).
    pub flow: u64,
    pub step: u16,
    /// `SCHEMA_HASH` of the step's layout.
    pub schema: [u8; 8],
    pub vars: Vec<Vec<u8>>,
    /// Length cap for each awaited call's result, in order.
    pub caps: Vec<u32>,
}

/// Arguments of a finalizer.
#[derive(BorshSerialize, BorshDeserialize, BorshSchema, Clone, Debug, PartialEq, Eq)]
pub struct FinalizeArgs {
    pub flow: u64,
    /// The step whose resume receipt this finalizer follows.
    pub step: u16,
    /// Only the outermost finalizer (attached by the entry method) reports
    /// to the caller.
    pub outermost: bool,
}

/// How a flow ended, passed up from finalizer to finalizer as an ordinary
/// successful value.
#[derive(BorshSerialize, BorshDeserialize, BorshSchema, Clone, Debug, PartialEq, Eq)]
pub enum FlowOutcome {
    /// The bytes the caller receives: the encoded return value, or a
    /// forwarded call's result.
    Done(Vec<u8>),
    /// The flow's error, a panic, or a forwarded call that reverted.
    Failed(Vec<u8>),
}

/// The raw result of one awaited call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RawResult {
    Successful(Vec<u8>),
    Failed,
    TooLong(usize),
}

/// How a generated step function exits.
pub enum Exit<R> {
    Return(R),
    Await { calls: Vec<Pending>, next: Continuation },
    Forward(Pending),
}

/// A step's result with the flow's success value still typed.
pub enum Outcome<T> {
    Await { calls: Vec<Pending>, next: Continuation },
    Forward(Pending),
    Done(T),
    Fail(String),
}

/// A step's result with the success value encoded (JSON).
pub enum StepResult {
    Await { calls: Vec<Pending>, next: Continuation },
    Forward(Pending),
    Done(Vec<u8>),
    Fail(String),
}

/// `return v` inside a flow.
pub fn returning<R>(value: R) -> Exit<R> {
    Exit::Return(value)
}

/// `return call.forward()` inside a flow.
pub fn forwarding<R>(call: Pending) -> Exit<R> {
    Exit::Forward(call)
}

impl<T> Outcome<T> {
    /// Whether the flow ends with this outcome (anything but an `.await`).
    pub fn ends_flow(&self) -> bool {
        !matches!(self, Outcome::Await { .. })
    }
}

impl<R> Exit<R> {
    /// Maps a flow's return value to an outcome, through `f`.
    pub fn into_outcome<T>(self, f: impl FnOnce(R) -> Result<T, String>) -> Outcome<T> {
        match self {
            Exit::Return(r) => match f(r) {
                Ok(v) => Outcome::Done(v),
                Err(e) => Outcome::Fail(e),
            },
            Exit::Await { calls, next } => Outcome::Await { calls, next },
            Exit::Forward(p) => Outcome::Forward(p),
        }
    }
}

/// Error message for a flow that returned `Err(e)`: `Display` if the error
/// implements it, otherwise `Debug`. Call as `(&&ErrorMessage(&e)).flow_message()`.
pub struct ErrorMessage<'a, E>(pub &'a E);

pub trait ViaDisplay {
    fn flow_message(&self) -> String;
}
impl<E: std::fmt::Display> ViaDisplay for &ErrorMessage<'_, E> {
    fn flow_message(&self) -> String {
        self.0.to_string()
    }
}

pub trait ViaDebug {
    fn flow_message(&self) -> String;
}
impl<E: std::fmt::Debug> ViaDebug for ErrorMessage<'_, E> {
    fn flow_message(&self) -> String {
        format!("{:?}", self.0)
    }
}

impl<T: serde::Serialize> Outcome<T> {
    pub fn into_step_result(self) -> StepResult {
        match self {
            Outcome::Await { calls, next } => StepResult::Await { calls, next },
            Outcome::Forward(p) => StepResult::Forward(p),
            Outcome::Done(v) => StepResult::Done(
                serde_json::to_vec(&v)
                    .unwrap_or_else(|_| env::panic_str("near-flow: failed to serialize result")),
            ),
            Outcome::Fail(msg) => StepResult::Fail(msg),
        }
    }
}

/// Static description of one flow.
pub struct FlowMeta {
    pub name: &'static str,
    pub resume_method: &'static str,
    pub finalize_method: &'static str,
    /// `SCHEMA_HASH` per step.
    pub schemas: &'static [[u8; 8]],
}

impl FlowMeta {
    /// The continuation for `step`, carrying the current flow id.
    pub fn continuation(&'static self, step: u16, vars: Vec<Vec<u8>>, caps: Vec<u32>) -> Continuation {
        Continuation { flow: current_flow(), step, schema: self.schemas[step as usize], vars, caps }
    }

    pub fn schema_matches(&self, cont: &Continuation) -> bool {
        self.schemas.get(cont.step as usize) == Some(&cont.schema)
    }
}

/// Function pointers into one flow's generated code, for the runtime and for
/// the tester.
pub struct FlowHandle<C> {
    pub meta: &'static FlowMeta,
    pub resume: fn(&mut C, Continuation, Vec<RawResult>) -> StepResult,
}

impl<C> Clone for FlowHandle<C> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<C> Copy for FlowHandle<C> {}

// ---------------------------------------------------------------------------
// Captured locals
// ---------------------------------------------------------------------------

/// Carries the (inferred) type of a captured local from the step where it is
/// bound to the steps where it is restored, all within one function body.
pub struct Witness<T>(PhantomData<fn() -> T>);

impl<T> Witness<T> {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Witness(PhantomData)
    }

    #[inline(always)]
    pub fn bind(&self, _value: &T) {}
}

impl<T: BorshDeserialize> Witness<T> {
    pub fn restore(&self, bytes: Option<Vec<u8>>) -> T {
        let bytes = bytes.unwrap_or_else(|| env::panic_str("near-flow: missing captured local"));
        T::try_from_slice(&bytes)
            .unwrap_or_else(|_| env::panic_str("near-flow: failed to decode captured local"))
    }
}

/// Serializes a captured local and forgets it: it continues to exist only in
/// the continuation (and is dropped when the next step restores and ends it).
pub fn stash<T: BorshSerialize>(value: T) -> Vec<u8> {
    let bytes = borsh::to_vec(&value)
        .unwrap_or_else(|_| env::panic_str("near-flow: failed to serialize captured local"));
    std::mem::forget(value);
    bytes
}

pub fn into_awaitable<A: Awaitable>(a: A) -> A {
    a
}

pub fn resume_awaitable<A: Awaitable>(
    _witness: &Witness<A>,
    results: &mut dyn Iterator<Item = RawResult>,
) -> A::Output {
    A::resume(results)
}

/// The calls an `.await` schedules, and each one's result length cap: the
/// call's own, else the contract's (`#[flows(max_result_len = ..)]`), else
/// the default.
pub fn await_calls<A: Awaitable>(a: A, contract_cap: Option<usize>) -> (Vec<Pending>, Vec<u32>) {
    let mut calls = Vec::new();
    a.into_pending(&mut calls);
    if calls.is_empty() {
        env::panic_str("near-flow: nothing to await");
    }
    let caps = calls
        .iter()
        .map(|p| {
            let cap = p.max_result_len.or(contract_cap).unwrap_or(config::MAX_RESULT_LEN);
            u32::try_from(cap).unwrap_or(u32::MAX)
        })
        .collect();
    (calls, caps)
}

pub fn forward_pending<T>(f: Forwarded<T>) -> Pending {
    f.pending
}

// ---------------------------------------------------------------------------
// `?` inside flows
// ---------------------------------------------------------------------------

/// Stable stand-in for `Try`, used to rewrite `?` inside flow bodies.
pub trait FlowTry {
    type Output;
    type Residual;
    fn branch(self) -> ControlFlow<Self::Residual, Self::Output>;
}

impl<T, E> FlowTry for Result<T, E> {
    type Output = T;
    type Residual = Result<Infallible, E>;
    fn branch(self) -> ControlFlow<Self::Residual, T> {
        match self {
            Ok(v) => ControlFlow::Continue(v),
            Err(e) => ControlFlow::Break(Err(e)),
        }
    }
}

impl<T> FlowTry for Option<T> {
    type Output = T;
    type Residual = Option<Infallible>;
    fn branch(self) -> ControlFlow<Self::Residual, T> {
        match self {
            Some(v) => ControlFlow::Continue(v),
            None => ControlFlow::Break(None),
        }
    }
}

pub trait FlowFromResidual<R> {
    fn from_residual(residual: R) -> Self;
}

impl<T, E, F: From<E>> FlowFromResidual<Result<Infallible, E>> for Result<T, F> {
    fn from_residual(residual: Result<Infallible, E>) -> Self {
        match residual {
            Err(e) => Err(From::from(e)),
            Ok(never) => match never {},
        }
    }
}

impl<T> FlowFromResidual<Option<Infallible>> for Option<T> {
    fn from_residual(_: Option<Infallible>) -> Self {
        None
    }
}

// ---------------------------------------------------------------------------
// The current flow
// ---------------------------------------------------------------------------

thread_local! {
    // Wasm is single-threaded: this is a plain static there.
    static CURRENT_FLOW: Cell<u64> = const { Cell::new(0) };
}

const NEXT_FLOW_KEY: &[u8] = b"__nf:next_flow";

/// The id of the flow whose step is running (0 if it has none yet).
pub fn current_flow() -> u64 {
    CURRENT_FLOW.with(Cell::get)
}

/// The current flow's id, allocating one (from a counter in storage) if it
/// has none yet.
pub(crate) fn current_flow_or_allocate() -> u64 {
    let id = current_flow();
    if id != 0 {
        return id;
    }
    let next = env::storage_read(NEXT_FLOW_KEY)
        .and_then(|b| u64::try_from_slice(&b).ok())
        .unwrap_or(0)
        .wrapping_add(1)
        .max(1);
    env::storage_write(NEXT_FLOW_KEY, &borsh::to_vec(&next).unwrap());
    CURRENT_FLOW.with(|c| c.set(next));
    next
}

/// Called at the start of every step with the continuation's flow id.
pub fn begin_step(flow: u64) {
    CURRENT_FLOW.with(|c| c.set(flow));
}

/// Called after every step: when the flow ends (`Ok`, `Err`, forward), its
/// locks are released.
pub fn end_step<T>(outcome: &Outcome<T>) {
    if outcome.ends_flow() {
        crate::locks::release_flow(current_flow());
    }
    CURRENT_FLOW.with(|c| c.set(0));
}

// ---------------------------------------------------------------------------
// Receipts
// ---------------------------------------------------------------------------

fn current_account() -> near_sdk::AccountId {
    env::current_account_id()
}

/// A call to one of this contract's own generated methods.
fn own_call(method: &str, args: Vec<u8>, gas: near_sdk::Gas, weight: u64) -> Promise {
    Promise::new(current_account()).function_call_weight(
        method.to_owned(),
        args,
        NearToken::from_yoctonear(0),
        gas,
        GasWeight(weight),
    )
}

/// `calls` (joined), then resume with `next`, then a finalizer for it.
/// Returns the finalizer, which the caller returns with `promise_return`.
fn schedule_step(meta: &FlowMeta, calls: Vec<Pending>, next: Continuation, outermost: bool) -> Promise {
    let mut calls = calls.into_iter().map(Pending::build);
    let first = calls.next().unwrap_or_else(|| env::panic_str("near-flow: nothing to await"));
    let joined = calls.fold(first, Promise::and);
    let finalize_args = FinalizeArgs { flow: next.flow, step: next.step, outermost };
    let resume_args = borsh::to_vec(&next).unwrap_or_else(|_| env::panic_str("near-flow: continuation"));
    let resume = own_call(meta.resume_method, resume_args, config::RESUME_GAS, config::RESUME_WEIGHT);
    let finalize =
        own_call(meta.finalize_method, borsh::to_vec(&finalize_args).unwrap(), config::FINALIZE_GAS, 0);
    joined.then(resume).then(finalize)
}

/// A receipt that fails with `message`, so the flow's caller sees a failure
/// after the flow's own state has committed.
fn reject(message: &[u8]) -> Promise {
    own_call("__flow_reject", message.to_vec(), config::REJECT_GAS, 0)
}

/// Called by the public entry method after step 0.
pub fn entry<C: 'static, T: serde::Serialize>(
    handle: FlowHandle<C>,
    outcome: Outcome<T>,
) -> PromiseOrValue<T> {
    #[cfg(all(feature = "tester", not(target_arch = "wasm32")))]
    if crate::tester::active() {
        return crate::tester::record_start(handle, outcome);
    }

    match outcome {
        Outcome::Done(v) => PromiseOrValue::Value(v),
        // `Err` in step 0 reverts the step, as near-sdk's `#[handle_result]`
        // does: nothing external has happened yet.
        Outcome::Fail(msg) => env::panic_str(&msg),
        Outcome::Await { calls, next } => {
            PromiseOrValue::Promise(schedule_step(handle.meta, calls, next, true))
        }
        // No finalizer above step 0: the caller receives the callee's result
        // directly. (The flow's locks were released when step 0 ended.)
        Outcome::Forward(p) => PromiseOrValue::Promise(p.build()),
    }
}

/// Reads the results of the awaited calls in a resume receipt, each with its
/// length cap.
pub fn read_results(caps: &[u32]) -> Vec<RawResult> {
    (0..env::promise_results_count())
        .map(|i| {
            let cap = caps.get(i as usize).map(|&c| c as usize).unwrap_or(config::MAX_RESULT_LEN);
            match env::promise_result_checked(i, cap) {
                Ok(bytes) => RawResult::Successful(bytes),
                Err(PromiseError::TooLong(len)) => RawResult::TooLong(len),
                Err(_) => RawResult::Failed,
            }
        })
        .collect()
}

/// Checks a continuation's layout before resuming it. A mismatch panics, so
/// the finalizer sees a failed step.
pub fn check_schema(meta: &FlowMeta, cont: &Continuation) {
    if !meta.schema_matches(cont) {
        env::panic_str(&format!(
            "near-flow: flow `{}` cannot resume step {}: unknown layout (contract upgraded?)",
            meta.name, cont.step
        ));
    }
}

fn return_outcome(outcome: &FlowOutcome) {
    env::value_return(borsh::to_vec(outcome).unwrap());
}

/// The end of a resume receipt: schedule the next call (returning its
/// finalizer), or report how the flow ended.
pub fn finish_resume(meta: &FlowMeta, result: StepResult) {
    match result {
        StepResult::Await { calls, next } => schedule_step(meta, calls, next, false).as_return().detach(),
        StepResult::Forward(p) => {
            p.build().then(own_call("__flow_wrap", Vec::new(), config::WRAP_GAS, 0)).as_return().detach()
        }
        StepResult::Done(bytes) => return_outcome(&FlowOutcome::Done(bytes)),
        StepResult::Fail(msg) => return_outcome(&FlowOutcome::Failed(msg.into_bytes())),
    }
}

/// A finalizer: reads its resume step's result (re-routed through any
/// finalizers below), catches a panic, and passes the outcome up, or, if
/// outermost, reports it to the caller.
pub fn finalize(meta: &FlowMeta, args: FinalizeArgs) {
    let outcome = match env::promise_result_checked(0, usize::MAX) {
        Ok(bytes) => FlowOutcome::try_from_slice(&bytes).ok(),
        Err(_) => None,
    };
    let outcome = outcome.unwrap_or_else(|| {
        // The step panicked and its changes were reverted. Compensation lives
        // in flow code, so there is nothing to undo here: release the flow's
        // locks and report the failure.
        crate::locks::release_flow(args.flow);
        FlowOutcome::Failed(
            format!("near-flow: flow `{}` failed: step {} panicked", meta.name, args.step).into_bytes(),
        )
    });
    if !args.outermost {
        return return_outcome(&outcome);
    }
    match outcome {
        FlowOutcome::Done(bytes) => env::value_return(&bytes),
        FlowOutcome::Failed(msg) => reject(&msg).as_return().detach(),
    }
}

/// Body of the contract-wide `__flow_wrap`: turns a forwarded call's result
/// into a `FlowOutcome`.
pub fn wrap() {
    let outcome = match env::promise_result_checked(0, usize::MAX) {
        Ok(bytes) => FlowOutcome::Done(bytes),
        Err(_) => FlowOutcome::Failed(b"near-flow: the forwarded call reverted".to_vec()),
    };
    return_outcome(&outcome);
}

/// Schedules a detached call (recorded by the tester).
pub fn detach(p: Promise) {
    #[cfg(all(feature = "tester", not(target_arch = "wasm32")))]
    if crate::tester::active() {
        return crate::tester::record_detached(p);
    }
    p.detach();
}
