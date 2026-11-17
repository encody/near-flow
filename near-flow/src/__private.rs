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

use crate::call::{Awaitable, CallDescriptor, Forwarded};
use crate::config;

pub use crate::call::{Pick, PickOther, PickUnit, PickValue};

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
}

/// What a resume step tells its finalizer to do.
#[derive(BorshSerialize, BorshDeserialize, BorshSchema, Clone, Debug, PartialEq, Eq)]
pub enum StepOutcome {
    /// Schedule `calls`, then resume with `next`, then finalize.
    Await { calls: Vec<CallDescriptor>, next: Continuation },
    /// Tail call; the caller receives the callee's result.
    Forward(CallDescriptor),
    /// The flow finished; the payload is the JSON return value.
    Done(Vec<u8>),
    /// The flow returned `Err`; the payload is the error message.
    Fail(Vec<u8>),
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
    Await { calls: Vec<CallDescriptor>, next: Continuation },
    Forward(CallDescriptor),
    Aborted,
}

/// A step's result with the flow's success value still typed.
pub enum Outcome<T> {
    Await { calls: Vec<CallDescriptor>, next: Continuation },
    Forward(CallDescriptor),
    Done(T),
    Fail(String),
}

/// `return v` inside a flow.
pub fn returning<R>(value: R) -> Exit<R> {
    Exit::Return(value)
}

/// `return call.forward()` inside a flow.
pub fn forwarding<R>(call: CallDescriptor) -> Exit<R> {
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
            Exit::Forward(d) => Outcome::Forward(d),
            Exit::Aborted => env::panic_str("near-flow: unexpected abort exit"),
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
    pub fn into_step_outcome(self) -> StepOutcome {
        match self {
            Outcome::Await { calls, next } => StepOutcome::Await { calls, next },
            Outcome::Forward(d) => StepOutcome::Forward(d),
            Outcome::Done(v) => StepOutcome::Done(
                serde_json::to_vec(&v)
                    .unwrap_or_else(|_| env::panic_str("near-flow: failed to serialize result")),
            ),
            Outcome::Fail(msg) => StepOutcome::Fail(msg.into_bytes()),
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
    pub fn continuation(&'static self, step: u16, vars: Vec<Vec<u8>>) -> Continuation {
        Continuation { flow: current_flow(), step, schema: self.schemas[step as usize], vars }
    }

    pub fn schema_matches(&self, cont: &Continuation) -> bool {
        self.schemas.get(cont.step as usize) == Some(&cont.schema)
    }
}

/// Function pointers into one flow's generated code, for the runtime and for
/// [`crate::FlowTester`].
pub struct FlowHandle<C> {
    pub meta: &'static FlowMeta,
    pub resume: fn(&mut C, Continuation, Vec<RawResult>) -> StepOutcome,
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

pub fn await_calls<A: Awaitable>(a: A) -> Vec<CallDescriptor> {
    let mut calls = Vec::new();
    a.into_calls(&mut calls);
    if calls.is_empty() {
        env::panic_str("near-flow: nothing to await");
    }
    calls
}

pub fn forward_descriptor<T>(f: Forwarded<T>) -> CallDescriptor {
    f.descriptor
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

/// `calls` (joined), then resume with `next`, then finalize with `next`.
fn schedule_step(meta: &FlowMeta, calls: Vec<CallDescriptor>, next: Continuation) -> Promise {
    let mut calls = calls.into_iter().map(CallDescriptor::into_promise);
    let first = calls.next().unwrap_or_else(|| env::panic_str("near-flow: nothing to await"));
    let joined = calls.fold(first, Promise::and);
    let args = borsh::to_vec(&next).unwrap_or_else(|_| env::panic_str("near-flow: continuation"));
    let resume = Promise::new(current_account()).function_call_weight(
        meta.resume_method,
        args.clone(),
        NearToken::from_yoctonear(0),
        config::RESUME_GAS,
        GasWeight(config::RESUME_WEIGHT),
    );
    let finalize = Promise::new(current_account()).function_call_weight(
        meta.finalize_method,
        args,
        NearToken::from_yoctonear(0),
        config::FINALIZE_GAS,
        GasWeight(config::FINALIZE_WEIGHT),
    );
    joined.then(resume).then(finalize)
}

/// A receipt that fails with `message`, so the flow's caller sees a failure
/// after the flow's own state has committed.
fn reject(message: &[u8]) -> Promise {
    Promise::new(current_account()).function_call_weight(
        "__flow_reject",
        message.to_vec(),
        NearToken::from_yoctonear(0),
        config::REJECT_GAS,
        GasWeight(0),
    )
}

/// Called by the public entry method after step 0.
pub fn entry<C: 'static, T: serde::Serialize>(
    handle: FlowHandle<C>,
    outcome: Outcome<T>,
) -> PromiseOrValue<T> {
    #[cfg(not(target_arch = "wasm32"))]
    crate::tester::record_start(handle, &outcome);

    match outcome {
        Outcome::Done(v) => PromiseOrValue::Value(v),
        // `Err` in step 0 reverts the step, as near-sdk's `#[handle_result]`
        // does: nothing external has happened yet.
        Outcome::Fail(msg) => env::panic_str(&msg),
        Outcome::Await { calls, next } => PromiseOrValue::Promise(schedule_step(handle.meta, calls, next)),
        Outcome::Forward(d) => PromiseOrValue::Promise(d.into_promise()),
    }
}

/// Reads the results of the awaited calls in a resume receipt.
pub fn read_results() -> Vec<RawResult> {
    (0..env::promise_results_count())
        .map(|i| match env::promise_result_checked(i, config::MAX_RESULT_LEN) {
            Ok(bytes) => RawResult::Successful(bytes),
            Err(PromiseError::Failed) => RawResult::Failed,
            Err(PromiseError::TooLong(len)) => RawResult::TooLong(len),
            #[allow(unreachable_patterns)]
            Err(_) => RawResult::Failed,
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

/// The finalizer: judges the step's outcome and schedules whatever comes next.
pub fn finalize<C>(_contract: &mut C, handle: FlowHandle<C>, cont: Continuation) {
    let meta = handle.meta;
    let outcome = match env::promise_result_checked(0, usize::MAX) {
        Ok(bytes) => StepOutcome::try_from_slice(&bytes).ok(),
        Err(_) => None,
    };
    match outcome {
        Some(outcome) => act(meta, outcome),
        None => {
            // The step panicked and its changes were reverted. Compensation
            // lives in flow code, so there is nothing to undo here: release
            // the flow's locks and report the failure.
            crate::locks::release_flow(cont.flow);
            let msg = format!("near-flow: flow `{}` failed: step {} panicked", meta.name, cont.step);
            reject(msg.as_bytes()).as_return().detach();
        }
    }
}

fn act(meta: &FlowMeta, outcome: StepOutcome) {
    match outcome {
        StepOutcome::Await { calls, next } => {
            schedule_step(meta, calls, next).as_return().detach();
        }
        StepOutcome::Forward(d) => {
            d.into_promise().as_return().detach();
        }
        StepOutcome::Done(bytes) => env::value_return(&bytes),
        StepOutcome::Fail(msg) => {
            reject(&msg).as_return().detach();
        }
    }
}

/// Records a detached call for [`crate::FlowTester`].
pub fn record_detached(_d: &CallDescriptor) {
    #[cfg(not(target_arch = "wasm32"))]
    crate::tester::record_detached(_d);
}
