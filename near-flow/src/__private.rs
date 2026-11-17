//! Support code for `#[near_flow::flows]`. Not a stable API.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::convert::Infallible;
use std::marker::PhantomData;
use std::mem::ManuallyDrop;
use std::ops::ControlFlow;

use borsh::{BorshDeserialize, BorshSchema, BorshSerialize};
use near_sdk::{env, GasWeight, NearToken, Promise, PromiseError, PromiseOrValue};

pub use borsh;
pub use near_sdk;
pub use serde;
pub use serde_json;

use crate::call::{Awaitable, CallDescriptor, Forwarded};
use crate::config;
use crate::Compensate;

pub use crate::call::{Pick, PickOther, PickUnit, PickValue};

/// A suspended flow: which step to run next and the locals that live across
/// the `.await`, one Borsh blob each.
#[derive(BorshSerialize, BorshDeserialize, BorshSchema, Clone, Debug, Default, PartialEq, Eq)]
pub struct Continuation {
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

/// `return v` inside a flow: the value is computed, then live guards are
/// dropped in exiting mode (handing them to the registry).
pub fn returning<R>(value: R) -> Exit<R> {
    set_mode(DropMode::Exiting);
    Exit::Return(value)
}

/// `return call.forward()` inside a flow.
pub fn forwarding<R>(call: CallDescriptor) -> Exit<R> {
    set_mode(DropMode::Exiting);
    Exit::Forward(call)
}

impl<T> Outcome<T> {
    /// Whether live guards are kept (`true`) or compensated (`false`).
    pub fn keeps_guards(&self) -> bool {
        !matches!(self, Outcome::Fail(_))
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
    pub fn continuation(&'static self, step: u16, vars: Vec<Vec<u8>>) -> Continuation {
        Continuation { step, schema: self.schemas[step as usize], vars }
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
    pub abort: fn(&mut C, Continuation),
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
        match decode_exact::<T>(&bytes) {
            Some(v) => ManuallyDrop::into_inner(v),
            None => env::panic_str("near-flow: failed to decode captured local"),
        }
    }

    /// For abort mode, which must not fail: an undecodable local is skipped.
    pub fn restore_lenient(&self, bytes: Option<Vec<u8>>) -> Option<T> {
        bytes.and_then(|b| decode_exact::<T>(&b)).map(ManuallyDrop::into_inner)
    }
}

/// Decodes exactly `bytes`. A value with trailing bytes is leaked rather than
/// dropped (it may be a guard, whose drop has meaning).
fn decode_exact<T: BorshDeserialize>(bytes: &[u8]) -> Option<ManuallyDrop<T>> {
    let mut slice = bytes;
    let value = match T::deserialize(&mut slice) {
        Ok(v) => ManuallyDrop::new(v),
        Err(e) => {
            drop(e);
            return None;
        }
    };
    if slice.is_empty() {
        Some(value)
    } else {
        None
    }
}

/// Serializes a captured local and forgets it: it continues to exist only in
/// the continuation, so carrying a guard across an `.await` is not a drop.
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
// Guards: drop mode and the per-receipt registry
// ---------------------------------------------------------------------------

/// What a `Guard` does when dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropMode {
    /// Mid-flow: dropping an unresolved guard is a bug (panics).
    Running,
    /// The flow is returning: guards go to the registry.
    Exiting,
    /// A panicked step is being compensated: guards go to the registry.
    Aborting,
}

struct Deposited {
    value: Box<dyn Any>,
    on_ok: bool,
    compensate: fn(Box<dyn Any>, &mut dyn Any),
}

thread_local! {
    // Wasm is single-threaded: these are plain statics there.
    static MODE: Cell<DropMode> = const { Cell::new(DropMode::Running) };
    static REGISTRY: RefCell<Vec<Deposited>> = const { RefCell::new(Vec::new()) };
}

pub fn guard_drop_mode() -> DropMode {
    MODE.with(Cell::get)
}

fn set_mode(mode: DropMode) {
    MODE.with(|m| m.set(mode));
}

/// Called at the start of every step (and of abort mode).
pub fn begin_step(abort: bool) {
    set_mode(if abort { DropMode::Aborting } else { DropMode::Running });
    REGISTRY.with(|r| r.borrow_mut().clear());
}

fn compensate_erased<T: Compensate>(value: Box<dyn Any>, contract: &mut dyn Any) {
    let Ok(value) = value.downcast::<T>() else { return };
    if let Some(c) = contract.downcast_mut::<T::Contract>() {
        value.compensate(c);
    } else if let Some(unit) = (&mut () as &mut dyn Any).downcast_mut::<T::Contract>() {
        // Compensations that need no contract state (`Contract = ()`).
        value.compensate(unit);
    } else {
        env::log_str(&format!(
            "near-flow: cannot compensate `{}`: its `Compensate::Contract` is not this contract",
            std::any::type_name::<T>()
        ));
    }
}

pub(crate) fn deposit_guard<T: Compensate>(value: T) {
    REGISTRY.with(|r| {
        r.borrow_mut().push(Deposited {
            value: Box::new(value),
            on_ok: T::ON_OK,
            compensate: compensate_erased::<T>,
        })
    });
}

/// Resolves the guards handed in while the flow exited: kept when `ok`
/// (unless `ON_OK`), compensated otherwise. Restores running mode.
pub fn settle_guards<C: 'static>(contract: &mut C, ok: bool) {
    set_mode(DropMode::Running);
    let deposited = REGISTRY.with(|r| std::mem::take(&mut *r.borrow_mut()));
    for d in deposited {
        if !ok || d.on_ok {
            (d.compensate)(d.value, contract as &mut dyn Any);
        }
    }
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
        Outcome::Fail(msg) => PromiseOrValue::Promise(reject(msg.as_bytes())),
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
pub fn finalize<C>(contract: &mut C, handle: FlowHandle<C>, cont: Continuation) {
    let meta = handle.meta;
    let outcome = match env::promise_result_checked(0, usize::MAX) {
        Ok(bytes) => StepOutcome::try_from_slice(&bytes).ok(),
        Err(_) => None,
    };
    match outcome {
        Some(outcome) => act(meta, outcome),
        None => {
            // The step panicked: its changes were reverted, but the guards it
            // received are still live.
            let step = cont.step;
            if meta.schema_matches(&cont) {
                (handle.abort)(contract, cont);
            } else {
                env::log_str(&format!(
                    "near-flow: flow `{}` step {} has an unknown layout; no guards compensated",
                    meta.name, step
                ));
            }
            let msg = format!("near-flow: flow `{}` failed: step {} panicked", meta.name, step);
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
