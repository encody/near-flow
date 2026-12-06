//! Support code for `#[near_flow::flows]`. Not a stable API.

use std::cell::Cell;
use std::convert::Infallible;
use std::marker::PhantomData;
use std::ops::ControlFlow;

use borsh::{BorshDeserialize, BorshSchema, BorshSerialize};
use borsh_bounded::MaxBorshSize;
use near_sdk::{env, GasWeight, NearToken, Promise, PromiseError, PromiseOrValue};

pub use borsh;
pub use near_sdk;
pub use serde;
pub use serde_json;

use crate::call::{Awaitable, Forwarded, Pending};
use crate::config;

/// A suspended flow: which step to run next and the locals that live across
/// the `.await`, one Borsh blob each.
///
/// The one layout of the message: [`Continuation`] is it as written and
/// read, and [`bound::Continuation`] the same struct with each field's type
/// bounded, from which its largest encoding is derived (ADR 0003), so the
/// two can't drift apart.
#[derive(
    BorshSerialize, BorshDeserialize, BorshSchema, Clone, Debug, Default, PartialEq, Eq, MaxBorshSize,
)]
pub struct ContinuationOf<Vars, Caps, Trace, Labels, Notes> {
    /// The flow's id, or 0 if it has none yet (one is allocated when the
    /// flow first acquires a lock or awaits).
    pub flow: u64,
    pub step: u16,
    /// `SCHEMA_HASH`: the flow's code and this step's number.
    pub schema: [u8; 8],
    /// Static gas of this step's resume receipt: the step and the most
    /// expensive path after it, given the iterations its loops have left.
    pub reserve: u64,
    pub vars: Vars,
    /// Length cap for each awaited call's result, in order.
    pub caps: Caps,
    /// Trace id (`trace` feature only; empty otherwise).
    pub trace: Trace,
    /// Callee and method of the first awaited calls, for the trace (`trace`
    /// feature only); the results' count says how many more there are.
    pub labels: Labels,
    /// What the previous step learned after its own code ran, for the
    /// resume's first line.
    pub notes: Notes,
    /// Notes past the most a continuation carries.
    pub dropped_notes: u16,
}

/// A continuation as written and read.
pub type Continuation = ContinuationOf<Vec<Vec<u8>>, Vec<u32>, String, Vec<String>, Vec<String>>;

/// The continuation's largest encoding, derived from its type (ADR 0003):
/// [`Continuation`]'s layout, with every field bounded. `V` is the carried
/// locals, `W` what the step awaits; `LABELS` and `NOTES` are the contract's
/// `trace_labels` and `trace_notes`.
pub mod bound {
    use std::marker::PhantomData;

    use borsh::BorshSerialize;
    use borsh_bounded::{BoundedString, BoundedVec, MaxBorshSize};

    use crate::call::Awaitable;

    /// The longest trace id: a 32-byte seed in base58.
    pub const TRACE_ID_LEN: usize = 44;
    /// A label: the callee's account id, a space, its method cut to 64 bytes.
    pub const LABEL_LEN: usize = 64 + 1 + 64;
    /// A note: at most one trace line.
    pub const NOTE_LEN: usize = super::MAX_TRACE_LINE;

    /// [`super::ContinuationOf`] with every field bounded: `V` is the carried
    /// locals, `W` what the step awaits.
    pub type Continuation<V, W, const LABELS: usize, const NOTES: usize> = super::ContinuationOf<
        V,
        Caps<W>,
        BoundedString<TRACE_ID_LEN>,
        Labels<W, LABELS>,
        BoundedVec<BoundedString<NOTE_LEN>, NOTES>,
    >;

    /// One result cap per call `W` makes.
    pub struct Caps<W>(pub Vec<u32>, pub PhantomData<W>);

    impl<W: Awaitable> MaxBorshSize for Caps<W> {
        const MAX_BORSH_SIZE: usize = 4 + 4 * W::MAX_CALLS;
    }

    impl<W> BorshSerialize for Caps<W> {
        fn serialize<Wr: borsh::io::Write>(&self, w: &mut Wr) -> borsh::io::Result<()> {
            self.0.serialize(w)
        }
    }

    /// Labels for the first `LABELS` of the calls `W` makes.
    pub struct Labels<W, const LABELS: usize>(pub Vec<String>, pub PhantomData<W>);

    impl<W: Awaitable, const LABELS: usize> MaxBorshSize for Labels<W, LABELS> {
        const MAX_BORSH_SIZE: usize = {
            let n = if W::MAX_CALLS < LABELS { W::MAX_CALLS } else { LABELS };
            4 + n * (4 + LABEL_LEN)
        };
    }

    impl<W, const LABELS: usize> BorshSerialize for Labels<W, LABELS> {
        fn serialize<Wr: borsh::io::Write>(&self, w: &mut Wr) -> borsh::io::Result<()> {
            self.0.serialize(w)
        }
    }

    /// Carried locals as the continuation stores them: their count, then one
    /// length-prefixed Borsh blob each. `L` is `(&A, (&B, ()))`.
    pub struct Carried<L>(pub L);

    pub trait CarriedList {
        const COUNT: usize;
        const MAX: usize;
        fn write_blobs<Wr: borsh::io::Write>(&self, w: &mut Wr) -> borsh::io::Result<()>;
    }

    impl CarriedList for () {
        const COUNT: usize = 0;
        const MAX: usize = 0;
        fn write_blobs<Wr: borsh::io::Write>(&self, _: &mut Wr) -> borsh::io::Result<()> {
            Ok(())
        }
    }

    impl<H: MaxBorshSize + BorshSerialize, T: CarriedList> CarriedList for (&H, T) {
        const COUNT: usize = 1 + T::COUNT;
        const MAX: usize = (4usize + H::MAX_BORSH_SIZE).saturating_add(T::MAX);
        fn write_blobs<Wr: borsh::io::Write>(&self, w: &mut Wr) -> borsh::io::Result<()> {
            borsh::to_vec(self.0)?.serialize(w)?;
            self.1.write_blobs(w)
        }
    }

    impl<L: CarriedList> MaxBorshSize for Carried<L> {
        const MAX_BORSH_SIZE: usize = 4usize.saturating_add(L::MAX);
    }

    impl<L: CarriedList> BorshSerialize for Carried<L> {
        fn serialize<Wr: borsh::io::Write>(&self, w: &mut Wr) -> borsh::io::Result<()> {
            (L::COUNT as u32).serialize(w)?;
            self.0.write_blobs(w)
        }
    }

    /// Fails the build when the continuation an `.await` writes could be
    /// longer than the cap.
    pub fn fits<W: Awaitable, L: CarriedList, const LABELS: usize, const NOTES: usize>(_: &W, _: &L) {
        const {
            assert!(
                <Continuation<Carried<L>, W, LABELS, NOTES> as MaxBorshSize>::MAX_BORSH_SIZE
                    <= crate::config::MAX_CONTINUATION_LEN,
                "near-flow: what this `.await` carries can be longer than the continuation's cap \
                 (`near_flow::config::MAX_CONTINUATION_LEN`): carry smaller values, or lower the bounds in their types"
            )
        };
    }
}

/// Arguments of a finalizer.
#[derive(BorshSerialize, BorshDeserialize, BorshSchema, Clone, Debug, PartialEq, Eq, MaxBorshSize)]
pub struct FinalizeArgs {
    pub flow: u64,
    /// The step whose resume receipt this finalizer follows.
    pub step: u16,
    /// Only the outermost finalizer (attached by the entry method) reports
    /// to the caller.
    pub outermost: bool,
    /// Trace id (`trace` feature only).
    pub trace: borsh_bounded::BoundedString<{ bound::TRACE_ID_LEN }>,
}

/// Arguments of `__flow_wrap`.
#[derive(BorshSerialize, BorshDeserialize, BorshSchema, Clone, Debug, PartialEq, Eq, MaxBorshSize)]
pub struct WrapArgs {
    /// Index of the `.forward()` in the flow's exit table.
    pub exit: u16,
    /// Trace line prefix (`trace` feature only).
    pub trace_prefix: borsh_bounded::BoundedString<MAX_TRACE_LINE>,
}

/// Exit index meaning "a resume step panicked".
pub const PANICKED: u16 = u16::MAX;

/// How a flow ended, passed up from finalizer to finalizer as an ordinary
/// successful value.
#[derive(BorshSerialize, BorshDeserialize, BorshSchema, Clone, Debug, PartialEq, Eq)]
pub enum FlowOutcome {
    /// The bytes the caller receives: the encoded return value, or a
    /// forwarded call's result. `exit` indexes the flow's exit table.
    Done { value: Vec<u8>, exit: u16 },
    /// The flow's error, a panic ([`PANICKED`]), or a forwarded call that
    /// reverted.
    Failed { error: Vec<u8>, exit: u16 },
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
    Return(R, u16),
    Await { calls: Vec<Pending>, next: Continuation },
    Forward(Pending, u16),
}

/// A step's result with the flow's success value still typed.
pub enum Outcome<T> {
    Await { calls: Vec<Pending>, next: Continuation },
    Forward(Pending, u16),
    Done(T, u16),
    Fail(String, u16),
}

/// A step's result with the success value encoded (JSON).
pub enum StepResult {
    Await { calls: Vec<Pending>, next: Continuation },
    Forward(Pending, u16),
    Done(Vec<u8>, u16),
    Fail(String, u16),
}

/// `return v` inside a flow.
pub fn returning<R>(value: R, exit: u16) -> Exit<R> {
    Exit::Return(value, exit)
}

/// `return call.forward()` inside a flow.
pub fn forwarding<R>(call: Pending, exit: u16) -> Exit<R> {
    Exit::Forward(call, exit)
}

/// The first `n` items in reverse, so `pop` yields them in order.
pub fn bounded_items<I: IntoIterator, const N: usize>(items: I) -> borsh_bounded::BoundedVec<I::Item, N> {
    let mut items = borsh_bounded::BoundedVec::truncating(items);
    items.as_mut_slice().reverse();
    items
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
            Exit::Return(r, exit) => match f(r) {
                Ok(v) => Outcome::Done(v, exit),
                Err(e) => Outcome::Fail(e, exit),
            },
            Exit::Await { calls, next } => Outcome::Await { calls, next },
            Exit::Forward(p, exit) => Outcome::Forward(p, exit),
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
            Outcome::Forward(p, exit) => StepResult::Forward(p, exit),
            Outcome::Done(v, exit) => StepResult::Done(
                serde_json::to_vec(&v)
                    .unwrap_or_else(|_| env::panic_str("near-flow: failed to serialize result")),
                exit,
            ),
            Outcome::Fail(msg, exit) => StepResult::Fail(msg, exit),
        }
    }
}

/// Type-checks that a flow without a spelled-out `Result<T, E>` return type
/// does not return a `Result` through an alias: `ReturnProbe::<R>(..).kind()`
/// is [`ResultReturnMustBeSpelledOut`] exactly when `R` is a `Result`.
pub struct ReturnProbe<R>(pub PhantomData<R>);

pub struct InfallibleReturn;

/// A flow's `Result` return type must be written `Result<T, E>`, not as an
/// alias, so that its `Err` fails the flow.
///
/// ```compile_fail
/// use near_sdk::{near, PanicOnDefault};
///
/// pub type Res<T> = Result<T, String>;
///
/// #[near(contract_state)]
/// #[derive(PanicOnDefault)]
/// pub struct C {}
///
/// #[near_flow::flows]
/// #[near]
/// impl C {
///     pub async fn f(&mut self) -> Res<u64> {
///         Err("e".into())
///     }
/// }
/// ```
pub struct ResultReturnMustBeSpelledOut;

/// Doctests of what `#[flows]` refuses, or warns of, at compile time. Gas
/// statements are runtime values, so any expression works, in nested blocks
/// too:
///
/// ```
/// use near_sdk::{near, Gas, PanicOnDefault};
///
/// #[near(contract_state)]
/// #[derive(PanicOnDefault)]
/// pub struct C {
///     n: u64,
/// }
///
/// #[near_flow::flows(unprofiled)]
/// #[near]
/// impl C {
///     pub async fn f(&mut self) -> u64 {
///         if self.n > 1 {
///             near_flow::gas_hint!(Gas::from_tgas(self.n));
///         }
///         near_flow::gas_override!(Gas::from_tgas(5));
///         1
///     }
/// }
/// ```
///
/// A budget within `warn_prepaid_gas_above` gives no warning:
///
/// ```
/// #![deny(deprecated)]
/// use near_sdk::{near, Gas, PanicOnDefault};
///
/// #[near(contract_state)]
/// #[derive(PanicOnDefault)]
/// pub struct C {}
///
/// #[near_flow::flows(unprofiled, warn_prepaid_gas_above = Gas::from_tgas(1000))]
/// #[near]
/// impl C {
///     pub async fn f(&mut self) -> u64 {
///         1
///     }
/// }
/// ```
///
/// One above it does:
///
/// ```compile_fail
/// #![deny(deprecated)]
/// use near_sdk::{near, Gas, PanicOnDefault};
///
/// #[near(contract_state)]
/// #[derive(PanicOnDefault)]
/// pub struct C {}
///
/// #[near_flow::flows(unprofiled, warn_prepaid_gas_above = Gas::from_tgas(1))]
/// #[near]
/// impl C {
///     pub async fn f(&mut self) -> u64 {
///         1
///     }
/// }
/// ```
///
/// An unprofiled flow's declared minimum counts too (500 Tgas by default):
///
/// ```compile_fail
/// #![deny(deprecated)]
/// use near_sdk::{near, Gas, PanicOnDefault};
///
/// #[near(contract_state)]
/// #[derive(PanicOnDefault)]
/// pub struct C {}
///
/// #[near_flow::flows]
/// #[near]
/// impl C {
///     #[flow(unprofiled, min_prepaid_gas = Gas::from_tgas(600))]
///     pub async fn f(&mut self) -> u64 {
///         1
///     }
/// }
/// ```
pub struct CompileTimeChecks;

impl<T, E> ReturnProbe<Result<T, E>> {
    pub fn kind(&self) -> ResultReturnMustBeSpelledOut {
        ResultReturnMustBeSpelledOut
    }
}

pub trait ProbeInfallible {
    fn kind(&self) -> InfallibleReturn {
        InfallibleReturn
    }
}
impl<R> ProbeInfallible for ReturnProbe<R> {}

/// Gas for the receipts of one step, in gas units. Step 0 is the entry.
pub struct StepGas {
    /// Static gas of the finalizer after it (plus `REJECT_GAS` when outermost).
    pub finalize: u64,
    /// Minimum static gas of each awaited call the step resumes from.
    pub calls: &'static [u64],
    /// Minimum static gas of each call the step's receipt detaches.
    pub detached: &'static [u64],
    /// Minimum static gas of a call the step's receipt forwards to.
    pub forward: u64,
    /// The step's layout hash, which `flow-gas.lock` records.
    pub layout: u64,
}

/// Static description of one flow.
pub struct FlowMeta {
    pub name: &'static str,
    /// The contract crate's package name (`profile` feature only; empty
    /// otherwise).
    pub package: &'static str,
    /// Prepaid gas the most expensive path needs, checked before step 0.
    pub budget: u64,
    /// Per step (index 0, the entry, is unused).
    pub gas: &'static [StepGas],
    pub resume_method: &'static str,
    pub finalize_method: &'static str,
    /// `SCHEMA_HASH` per step.
    pub schemas: &'static [[u8; 8]],
    /// Where the flow is declared (`file:line`).
    pub entry: &'static str,
    /// Per step: the `.await` it resumes from (empty for step 0 and joins).
    pub steps: &'static [&'static str],
    /// Exit points: (kind, `file:line`), indexed by `FlowOutcome`'s `exit`.
    pub exits: &'static [(&'static str, &'static str)],
    /// Bounded loops and `join_at_most`s: what each is, and where, indexed as
    /// the step code passes them to [`trace_bound`].
    pub bounds: &'static [&'static str],
    /// A receipt using more than this percentage of its reservation is
    /// reported (`#[flows(report_gas_above_percent = ..)]`).
    pub report_gas_above_percent: u8,
    /// `#[flow(unprofiled)]` (ADR 0007): planned from the defaults, calls
    /// are built with their own settings, unchecked, resume receipts share
    /// unused gas with them, and nothing is logged for profiling.
    pub unprofiled: bool,
    /// The most calls an `.await` labels, and notes a continuation carries
    /// (`#[flows(trace_labels = .., trace_notes = ..)]`).
    pub trace_labels: u8,
    pub trace_notes: u8,
}

impl FlowMeta {
    /// The static gas planned for call `i` that `step` resumes from: `None`
    /// when the flow is unprofiled or the call was never profiled, so its
    /// settings apply unchecked.
    pub(crate) fn planned_call(&self, step: u16, i: usize) -> Option<near_sdk::Gas> {
        self.planned(self.gas.get(step as usize).and_then(|g| g.calls.get(i)).copied().unwrap_or(0))
    }

    /// The static gas planned for `step`'s forwarded call, as
    /// [`FlowMeta::planned_call`].
    pub(crate) fn planned_forward(&self, step: u16) -> Option<near_sdk::Gas> {
        self.planned(self.gas.get(step as usize).map_or(0, |g| g.forward))
    }

    /// A profiled bound is never 0: 0 is "never profiled". A profiling build
    /// observes settings rather than enforcing the bounds it is replacing.
    fn planned(&self, gas: u64) -> Option<near_sdk::Gas> {
        self.checks_settings().then_some(()).filter(|_| gas > 0).map(|_| near_sdk::Gas::from_gas(gas))
    }

    fn checks_settings(&self) -> bool {
        !self.unprofiled && !PROFILE
    }

    /// The NEP-264 weight of a resume receipt. A profiled resume step's
    /// static gas covers the rest of its path; an unprofiled one's covers
    /// only the defaults, so it shares unused gas with the calls (ADR 0007).
    pub fn resume_weight(&self) -> u64 {
        if self.unprofiled {
            config::UNPROFILED_RESUME_WEIGHT
        } else {
            config::RESUME_WEIGHT
        }
    }

    /// The continuation for `step`, whose resume receipt gets `reserve` gas.
    /// The flow gets an id now if it has none, and is recorded as in flight.
    pub fn continuation(
        &'static self,
        step: u16,
        vars: Vec<Vec<u8>>,
        calls: CallsMeta,
        reserve: u64,
    ) -> Continuation {
        let flow = current_flow_or_allocate();
        crate::drain::record_step(flow, self.name);
        let mut labels = calls.labels;
        labels.truncate(self.trace_labels as usize);
        for l in &mut labels {
            *l = borsh_bounded::BoundedString::<{ bound::LABEL_LEN }>::truncating(l).into_inner();
        }
        let (notes, dropped_notes) = self.cap_notes(take_notes());
        Continuation {
            flow,
            step,
            reserve,
            schema: self.schemas.get(step as usize).copied().unwrap_or_default(),
            vars,
            caps: calls.caps,
            trace: current_trace(),
            labels,
            notes,
            dropped_notes,
        }
    }

    /// At most `trace_notes` notes, each at most a trace line; how many were
    /// dropped.
    fn cap_notes(&self, mut notes: Vec<String>) -> (Vec<String>, u16) {
        let dropped = notes.len().saturating_sub(self.trace_notes as usize);
        notes.truncate(self.trace_notes as usize);
        for n in &mut notes {
            *n = borsh_bounded::BoundedString::<{ bound::NOTE_LEN }>::truncating(n).into_inner();
        }
        (notes, dropped as u16)
    }

    /// The exit at `index`, as `kind at file:line`.
    pub fn exit(&self, index: u16) -> String {
        match self.exits.get(index as usize) {
            Some((kind, loc)) => format!("{kind} at {loc}"),
            None => "unknown exit".to_owned(),
        }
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
    stash_unbounded(value)
}

/// [`stash`] for a local carried across an `.await`, which needs a bound.
pub fn stash_carried<T: BorshSerialize + borsh_bounded::MaxBorshSize>(value: T) -> Vec<u8> {
    stash_unbounded(value)
}

/// A local marked `#[flow(unbounded)]`.
pub fn stash_unbounded<T: BorshSerialize>(value: T) -> Vec<u8> {
    let bytes = borsh::to_vec(&value)
        .unwrap_or_else(|_| env::panic_str("near-flow: failed to serialize captured local"));
    std::mem::forget(value);
    bytes
}

/// The gas plan reserves for `N` calls at this `.await`.
pub fn check_calls<const N: usize, A: Awaitable>(_: &A) {
    const {
        assert!(
            A::CALLS == N,
            "near-flow: this `.await` makes calls its gas plan can't see: write `join_at_most::<N, _>(..)` \
             in the `.await` itself, and don't nest `join!`"
        )
    };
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
/// Per-call data of an `.await` that travels in the continuation.
pub struct CallsMeta {
    pub caps: Vec<u32>,
    pub labels: Vec<String>,
}

pub fn await_calls<A: Awaitable>(a: A, contract_cap: Option<usize>) -> (Vec<Pending>, CallsMeta) {
    let mut calls = Vec::new();
    a.into_pending(&mut calls);
    let caps = calls
        .iter()
        .map(|p| {
            let cap = p.max_result_len.or(contract_cap).unwrap_or(config::MAX_RESULT_LEN);
            u32::try_from(cap).unwrap_or(u32::MAX)
        })
        .collect();
    let labels = if TRACE { calls.iter().map(Pending::label).collect() } else { Vec::new() };
    (calls, CallsMeta { caps, labels })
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
    // Wasm is single-threaded: these are plain statics there.
    // `None` outside flow code; `Some(0)` in a step of a flow with no id yet.
    static CURRENT_FLOW: Cell<Option<u64>> = const { Cell::new(None) };
    static CURRENT_TRACE: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    static CURRENT_STEP: std::cell::RefCell<Option<StepState>> = const { std::cell::RefCell::new(None) };
    // The step that ended last: what its receipt schedules once the
    // generated method has its outcome.
    static ENDED_STEP: std::cell::RefCell<Option<StepState>> = const { std::cell::RefCell::new(None) };
}

#[derive(Clone)]
struct StepState {
    meta: &'static FlowMeta,
    step: u16,
    trace: String,
    /// The step's own `gas_hint!`s, summed, and `gas_override!`s, for
    /// profiling.
    hint: u64,
    exact: Option<u64>,
    /// What each call detached so far asks for, for profiling.
    detached_settings: Vec<(u64, bool)>,
    /// What creating the calls detached so far charged the receipt, as
    /// measured: a detached `Promise` is dropped, and its receipt created, at
    /// once.
    detached_gas: u64,
}

/// `f` of the step that ended last, without cloning it.
fn with_ended_step<R>(f: impl FnOnce(&StepState) -> R) -> Option<R> {
    ENDED_STEP.with(|s| s.borrow().as_ref().map(f))
}

/// Whether a `FlowTester` is driving this code.
fn tester_active() -> bool {
    #[cfg(all(feature = "tester", not(target_arch = "wasm32")))]
    return crate::tester::active();
    #[cfg(not(all(feature = "tester", not(target_arch = "wasm32"))))]
    false
}

fn current_trace() -> String {
    if TRACE {
        CURRENT_TRACE.with(|t| t.borrow().clone())
    } else {
        String::new()
    }
}

const NEXT_FLOW_KEY: &[u8] = b"__nf:next_flow";

/// The id of the flow whose step is running (0 if it has none yet).
pub fn current_flow() -> u64 {
    CURRENT_FLOW.with(Cell::get).unwrap_or(0)
}

pub(crate) fn in_flow() -> bool {
    CURRENT_FLOW.with(Cell::get).is_some()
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
    CURRENT_FLOW.with(|c| c.set(Some(next)));
    next
}

/// The flow state around a step: a flow's entry method may be called from
/// another flow's step, whose state must survive it.
pub struct OuterFlow {
    flow: Option<u64>,
    trace: String,
    step: Option<StepState>,
}

pub fn outer_flow() -> OuterFlow {
    OuterFlow {
        flow: CURRENT_FLOW.with(Cell::get),
        trace: current_trace(),
        step: CURRENT_STEP.with(|s| s.borrow().clone()),
    }
}

pub(crate) fn restore_flow(outer: OuterFlow) {
    CURRENT_FLOW.with(|c| c.set(outer.flow));
    CURRENT_STEP.with(|s| *s.borrow_mut() = outer.step);
    if TRACE {
        CURRENT_TRACE.with(|t| *t.borrow_mut() = outer.trace);
    }
}

/// Called at the start of every step with its continuation.
pub fn begin_step(meta: &'static FlowMeta, cont: &Continuation) {
    CURRENT_FLOW.with(|c| c.set(Some(cont.flow)));
    if TRACE {
        CURRENT_TRACE.with(|t| t.borrow_mut().clone_from(&cont.trace));
    }
    CURRENT_STEP.with(|s| {
        *s.borrow_mut() = Some(StepState {
            meta,
            step: cont.step,
            trace: cont.trace.clone(),
            hint: 0,
            exact: None,
            detached_settings: Vec::new(),
            detached_gas: 0,
        })
    });
}

/// Called after every step: when the flow ends (`Ok`, `Err`, forward), its
/// locks are released.
pub fn end_step<T>(outcome: &Outcome<T>, outer: OuterFlow) {
    if outcome.ends_flow() {
        crate::drain::end_flow(current_flow());
    }
    let ended = CURRENT_STEP.with(|s| s.borrow_mut().take());
    ENDED_STEP.with(|s| *s.borrow_mut() = ended);
    restore_flow(outer);
}

// ---------------------------------------------------------------------------
// Debug tracing
// ---------------------------------------------------------------------------

/// Whether near-flow was built with its `profile` feature.
pub const PROFILE: bool = cfg!(feature = "profile");

fn log_tag(meta: &FlowMeta, kind: &str, step: u16, fields: &str) {
    // No lockfile bounds to write, and `--check` would fail on them.
    if meta.unprofiled {
        return;
    }
    env::log_str(&format!("near-flow-profile: {} {} {kind} {step}{fields}", meta.package, meta.name));
}

fn log_step_tag(meta: &FlowMeta, kind: &str, step: u16) {
    let layout = meta.gas.get(step as usize).map_or(0, |g| g.layout);
    log_tag(meta, kind, step, &format!(" layout={layout:016x}"));
}

/// `gas_hint!`: adds to the current step's floor, for profiling.
pub fn step_gas_hint(gas: near_sdk::Gas) {
    CURRENT_STEP.with(|s| {
        if let Some(s) = s.borrow_mut().as_mut() {
            s.hint = s.hint.saturating_add(gas.as_gas());
        }
    });
}

/// `gas_override!`: adds to the current step's exact gas, for profiling.
pub fn step_gas_override(gas: near_sdk::Gas) {
    CURRENT_STEP.with(|s| {
        if let Some(s) = s.borrow_mut().as_mut() {
            s.exact = Some(s.exact.unwrap_or(0).saturating_add(gas.as_gas()));
        }
    });
}

/// Settings as tag fields: what each asks for, and which are overrides.
fn settings_fields(name: &str, settings: &[(u64, bool)]) -> String {
    format!(
        " {name}_settings={} {name}_overridden={}",
        joined(settings.iter().map(|s| s.0)),
        joined(settings.iter().enumerate().filter(|(_, s)| s.1).map(|(i, _)| i))
    )
}

fn joined<T: ToString>(items: impl Iterator<Item = T>) -> String {
    items.map(|i| i.to_string()).collect::<Vec<_>>().join(",")
}

/// What the receipt of the step that just ended creates, in creation order:
/// its detached calls, then its awaited calls (resuming into `next`) or its
/// forwarded call.
fn log_schedule(step: &StepState, next: Option<u16>, calls: &[Pending], forward: Option<&Pending>) {
    let mut fields = format!(
        " setting={} overridden={} detached={}{}",
        step.exact.unwrap_or(step.hint),
        u8::from(step.exact.is_some()),
        step.detached_settings.len(),
        settings_fields("detached", &step.detached_settings)
    );
    if let Some(next) = next {
        let settings: Vec<(u64, bool)> = calls.iter().map(Pending::setting).collect();
        fields.push_str(&format!(
            " next={next} calls={} prebuilt={}{}",
            calls.len(),
            joined(calls.iter().enumerate().filter(|(_, p)| p.prebuilt()).map(|(i, _)| i)),
            settings_fields("call", &settings)
        ));
    }
    if let Some(p) = forward {
        let (ask, exact) = p.setting();
        fields.push_str(&format!(
            " forward=1 forward_prebuilt={} forward_setting={ask} forward_overridden={}",
            u8::from(p.prebuilt()),
            u8::from(exact)
        ));
    }
    log_tag(step.meta, "schedule", step.step, &fields);
}

/// The gas planned for the forwarded call of the step that ended last, if
/// it was a flow step.
fn planned_forward() -> Option<near_sdk::Gas> {
    with_ended_step(|s| s.meta.planned_forward(s.step)).flatten()
}

/// A flow's forwarded call, built in the receipt of the step that ended last.
fn build_forward(p: Pending) -> Promise {
    if PROFILE {
        with_ended_step(|s| log_schedule(s, None, &[], Some(&p)));
    }
    p.build_in(planned_forward())
}

/// Logs what the step that ended last created when it neither awaits nor
/// forwards.
fn log_ended_step() {
    if PROFILE {
        with_ended_step(|s| log_schedule(s, None, &[], None));
    }
}

pub const fn gas_max(a: u64, b: u64) -> u64 {
    if a > b {
        a
    } else {
        b
    }
}

/// Fails the transaction before step 0 runs if it can't fund the flow's most
/// expensive path.
pub fn check_budget(meta: &FlowMeta) {
    let prepaid = env::prepaid_gas();
    if prepaid.as_gas() < meta.budget {
        env::panic_str(&format!(
            "near-flow: flow `{}` needs at least {} of prepaid gas ({} gas), got {}",
            meta.name,
            tgas(near_sdk::Gas::from_gas(meta.budget)),
            meta.budget,
            tgas(prepaid)
        ));
    }
}

/// Whether near-flow was built with its `trace` feature. Checked here, not
/// with `#[cfg]` in generated code, which would test the user crate's
/// features. When false, the tracing code and its strings compile away.
pub const TRACE: bool = cfg!(feature = "trace");

/// Trace lines are capped so one can never be the line that crosses a
/// receipt's log limits.
const MAX_TRACE_LINE: usize = 512;

fn log_trace(mut line: String) {
    if line.len() > MAX_TRACE_LINE {
        let mut end = MAX_TRACE_LINE - 3;
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        line.truncate(end);
        line.push_str("...");
    }
    env::log_str(&line);
}

fn tgas(gas: near_sdk::Gas) -> String {
    let tenths = gas.as_gas() / 100_000_000_000;
    format!("{}.{} Tgas", tenths / 10, tenths % 10)
}

fn prefix(meta: &FlowMeta, trace: &str) -> String {
    format!("near-flow: {} {}: ", meta.name, trace)
}

/// The entry receipt's trace line. Returns the new flow's trace id (empty
/// without the `trace` feature): the entry receipt's random seed, in full,
/// so an explorer search for it finds every receipt of the flow.
pub fn trace_start(meta: &FlowMeta) -> String {
    if PROFILE {
        log_step_tag(meta, "entry", 0);
    }
    if !TRACE {
        return String::new();
    }
    let seed = env::random_seed();
    let id = near_sdk::bs58::encode(&seed).into_string();
    log_trace(format!("{}started at {}, {}", prefix(meta, &id), meta.entry, tgas(env::prepaid_gas())));
    id
}

/// A resume receipt's trace line, written before the step's code runs.
/// A continuation's notes, each followed by `; `, and how many were dropped.
fn notes_text(cont: &Continuation) -> String {
    let mut notes: String = cont.notes.iter().map(|n| format!("{n}; ")).collect();
    if cont.dropped_notes > 0 {
        notes.push_str(&format!("{} more notes dropped; ", cont.dropped_notes));
    }
    notes
}

pub fn trace_resume(meta: &FlowMeta, cont: &Continuation, results: &[RawResult]) {
    if PROFILE {
        log_step_tag(meta, "resume", cont.step);
    }
    if !TRACE {
        if !cont.notes.is_empty() || cont.dropped_notes > 0 {
            log_trace(notes_line(meta, "", cont.flow, notes_text(cont).trim_end_matches("; ")));
        }
        return;
    }
    let at = meta.steps.get(cont.step as usize).copied().unwrap_or("");
    // Only the first calls are labelled; the rest are counted.
    let shown = cont.labels.len().min(results.len());
    let mut calls: Vec<String> = results[..shown]
        .iter()
        .zip(&cont.labels)
        .map(|(r, label)| {
            let status = match r {
                RawResult::Successful(_) => "committed",
                RawResult::Failed => "reverted",
                RawResult::TooLong(_) => "unreadable (too long)",
            };
            format!("{label} {status}")
        })
        .collect();
    if results.len() > shown {
        calls.push(format!("+{} more", results.len() - shown));
    }
    // Notes before the call list, so that the line's length cap cuts labels first.
    let notes = notes_text(cont);
    log_trace(format!(
        "{}step {} at {}, {notes}{}, {}",
        prefix(meta, &cont.trace),
        cont.step,
        at,
        calls.join("; "),
        tgas(env::prepaid_gas())
    ));
}

thread_local! {
    static NOTES: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn take_notes() -> Vec<String> {
    NOTES.with(|n| std::mem::take(&mut *n.borrow_mut()))
}

/// Trace lines are written before user code, so they can never be the log
/// that crosses the protocol's limits. What a step learns afterwards is a
/// note: the next resume's first line carries it, and when the flow ends in
/// this step, a detached `__flow_note` receipt does (its gas is in every
/// build's budget).
fn note(line: String) {
    #[cfg(all(feature = "tester", not(target_arch = "wasm32")))]
    if crate::tester::active() {
        crate::tester::note(line);
        return;
    }
    NOTES.with(|n| n.borrow_mut().push(line));
}

/// A note in tracing builds and tests only, built only there.
fn trace_note(line: impl FnOnce() -> String) {
    if TRACE || tester_active() {
        note(line());
    }
}

/// The prefix of a line about a flow: its trace id, or without the `trace`
/// feature its flow id.
fn flow_prefix(meta: &FlowMeta, trace: &str, flow: u64) -> String {
    if TRACE {
        prefix(meta, trace)
    } else {
        format!("near-flow: {} {flow}: ", meta.name)
    }
}

/// One line carrying a flow's notes, `text`.
fn notes_line(meta: &FlowMeta, trace: &str, flow: u64, text: &str) -> String {
    format!("{}{text}", flow_prefix(meta, trace, flow))
}

/// Schedules `__flow_note` for notes still pending as the flow ends.
fn send_notes(meta: &FlowMeta, flow: u64) {
    let notes = take_notes();
    if !notes.is_empty() {
        // The step has ended, so its trace id is the ended step's.
        let text = notes.join("; ");
        let line = with_ended_step(|s| notes_line(meta, &s.trace, flow, &text))
            .unwrap_or_else(|| notes_line(meta, "", flow, &text));
        // One trace line, as `__flow_note` logs it, which bounds its arguments.
        let line = borsh_bounded::BoundedString::<MAX_TRACE_LINE>::truncating(&line).into_inner();
        own_call("__flow_note", line.into_bytes(), config::NOTE_GAS, 0).detach();
    }
}

/// The longest report line [`report_usage`] notes, for the bound on its cost.
const MAX_REPORT_NOTE: u64 = 96;

/// `used` as a percentage of `reserve` when it is above `threshold` percent,
/// compared exactly: 90.5% is above 90.
pub(crate) fn over_threshold(used: u64, reserve: u64, threshold: u8) -> Option<u128> {
    let (used, reserve) = (u128::from(used), u128::from(reserve.max(1)));
    (used * 100 > reserve * u128::from(threshold)).then(|| used * 100 / reserve)
}

/// The report line for a receipt (`what`) whose own code used more than
/// `report_gas_above_percent` percent of `room`, the gas its reservation left it.
fn usage_report(meta: &FlowMeta, what: impl FnOnce() -> String, used: u64, room: u64) -> Option<String> {
    let percent = over_threshold(used, room, meta.report_gas_above_percent)?;
    Some(format!(
        "{} used {percent}% of the {} reserved for its own code",
        what(),
        tgas(near_sdk::Gas::from_gas(room))
    ))
}

/// Reports a resume receipt whose own code came close to the room its
/// reservation left it: `reserve`, less `children`, the static gas and fees
/// of the receipts it is yet to create, and less what the calls it detached
/// cost, which is measured. `children` leaves out those receipts' method name
/// and argument bytes, and a promise near-sdk's builder built counts no
/// static gas, so the room can come a little high: the report errs toward
/// silence. The code's share is the profiled bound, so this says how close
/// the code came to it. `own_rest` bounds the receipt's own
/// work after this point (returning, near-sdk's `STATE` write). Until ADR
/// 0002 A's regions measure it, the Wasm after this point (encoding the
/// continuation and `self`, building the promises) isn't counted, so a
/// report can come a little low. Not in tests, which have no real gas.
fn report_usage(meta: &FlowMeta, r: Reporting, children: u64, own_rest: u64) {
    if tester_active() {
        return;
    }
    let state = env::storage_read(b"STATE").map_or(0, |v| v.len() as u64);
    // The state may grow in this step: ADR 0002's 25% headroom.
    let state_write = config::fees::STATE_WRITE + config::fees::STATE_BYTE * 2 * (state + state / 4);
    let detached = with_ended_step(|s| s.detached_gas).unwrap_or(0);
    let used = env::used_gas()
        .as_gas()
        .saturating_sub(detached)
        .saturating_add(own_rest)
        .saturating_add(state_write);
    // An unprofiled resume receipt has its share of unused gas on top of its
    // reservation: what it was given is what it can run out of.
    let reserve = if meta.unprofiled { env::prepaid_gas().as_gas() } else { r.reserve };
    let room = reserve.saturating_sub(children).saturating_sub(detached);
    if let Some(line) = usage_report(meta, || format!("step {}", r.step), used, room) {
        note(line);
    }
}

/// What creating one function-call receipt with `args` bytes of arguments,
/// and `deps` data dependencies, still costs the receipt creating it.
fn receipt_fees(args: u64, deps: u64) -> u64 {
    config::fees::RECEIPT + config::fees::ARG_BYTE * args + config::fees::DATA_RECEIPT * deps
}

/// What a call not yet created still costs the receipt creating it, built
/// with at least `planned` static gas: that gas and the receipt's fees.
fn call_cost(p: &Pending, planned: near_sdk::Gas) -> u64 {
    p.static_gas(planned).as_gas() + receipt_fees(0, 0)
}

/// What returning `len` bytes still costs a receipt.
fn return_cost(len: usize) -> u64 {
    config::fees::RETURN + config::fees::DATA_BYTE * len as u64
}

/// Body of the contract-wide `__flow_note`: logs its argument, the receipt's
/// only line.
pub fn note_now() {
    let line = env::input().unwrap_or_default();
    log_trace(String::from_utf8_lossy(&line).into_owned());
}

/// A loop or `join_at_most` (`what`, with its location) reached its bound
/// `n`: the trace says so, since anything past it is dropped silently.
pub fn trace_bound(meta: &FlowMeta, bound: usize, n: u64) {
    trace_note(|| {
        let what = meta.bounds.get(bound).copied().unwrap_or("a bound");
        format!("{what} reached its bound ({n})")
    });
}

pub fn trace_join_bound<A: Awaitable, const N: usize>(
    meta: &FlowMeta,
    bound: usize,
    join: &crate::JoinAtMost<A, N>,
) {
    if join.len() == N {
        trace_bound(meta, bound, N as u64);
    }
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
fn schedule_step(
    meta: &FlowMeta,
    calls: Vec<Pending>,
    mut next: Continuation,
    reporting: Option<Reporting>,
) -> Promise {
    // The entry receipt isn't reported: its gas is the caller's.
    let outermost = reporting.is_none();
    if PROFILE {
        with_ended_step(|s| log_schedule(s, Some(next.step), &calls, None));
    }
    let gas = meta.gas.get(next.step as usize).unwrap_or_else(|| env::panic_str("near-flow: unknown step"));
    let finalize_args = FinalizeArgs {
        flow: next.flow,
        step: next.step,
        outermost,
        trace: borsh_bounded::BoundedString::truncating(&next.trace),
    };
    let finalize_args = borsh::to_vec(&finalize_args).unwrap();
    // The outermost finalizer may create `__flow_reject`.
    let reject = config::REJECT_GAS.as_gas() + config::RECEIPT_GAS.as_gas();
    let finalize_gas = gas.finalize + if outermost { reject } else { 0 };
    let encode = |next: &Continuation| {
        borsh::to_vec(next).unwrap_or_else(|_| env::panic_str("near-flow: continuation"))
    };
    let mut resume_args = encode(&next);
    if let Some(r) = reporting {
        // A `Promise` creates its receipt when dropped, after this report:
        // the calls, the resume and finalizer receipts, their static gas,
        // and returning the finalizer are all still to come.
        let calls_gas: u64 = calls
            .iter()
            .enumerate()
            .map(|(i, p)| call_cost(p, meta.planned_call(next.step, i).unwrap_or_default()))
            .sum();
        let resume_len = (resume_args.len() as u64) + MAX_REPORT_NOTE;
        let deps = next.caps.len().max(1) as u64;
        let children = calls_gas
            + receipt_fees(resume_len, deps)
            + receipt_fees(finalize_args.len() as u64, 1)
            + next.reserve
            + finalize_gas;
        report_usage(meta, r, children, config::fees::RETURN);
        let added = take_notes();
        if !added.is_empty() {
            let mut notes = std::mem::take(&mut next.notes);
            notes.extend(added);
            let (notes, dropped) = meta.cap_notes(notes);
            next.notes = notes;
            next.dropped_notes = next.dropped_notes.saturating_add(dropped);
            resume_args = encode(&next);
        }
    }
    let mut calls = calls.into_iter().enumerate().map(|(i, p)| p.build_in(meta.planned_call(next.step, i)));
    // An empty `join_at_most` resumes at once.
    let joined = calls.next().map(|first| calls.fold(first, Promise::and));
    let resume = own_call(
        meta.resume_method,
        resume_args,
        near_sdk::Gas::from_gas(next.reserve),
        meta.resume_weight(),
    );
    let finalize = own_call(meta.finalize_method, finalize_args, near_sdk::Gas::from_gas(finalize_gas), 0);
    match joined {
        Some(joined) => joined.then(resume).then(finalize),
        None => resume.then(finalize),
    }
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
        Outcome::Done(v, _) => {
            log_ended_step();
            send_notes(handle.meta, current_flow());
            PromiseOrValue::Value(v)
        }
        // `Err` in step 0 reverts the step, as near-sdk's `#[handle_result]`
        // does: nothing external has happened yet.
        Outcome::Fail(msg, _) => env::panic_str(&msg),
        Outcome::Await { calls, next } => {
            PromiseOrValue::Promise(schedule_step(handle.meta, calls, next, None))
        }
        // No finalizer above step 0: the caller receives the callee's result
        // directly. (The flow's locks were released when step 0 ended.)
        Outcome::Forward(p, _) => {
            send_notes(handle.meta, current_flow());
            PromiseOrValue::Promise(build_forward(p))
        }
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

/// Checks that a continuation was created by this code before resuming step
/// `step`. A mismatch panics, so the finalizer sees a failed step.
pub fn check_layout(meta: &FlowMeta, step: u16, schema: &[u8; 8]) {
    if meta.schemas.get(step as usize) != Some(schema) {
        env::panic_str(&format!(
            "near-flow: flow `{}` cannot resume step {step}: it was started by other code (contract upgraded \
             without draining?)",
            meta.name
        ));
    }
}

/// Refuses to resume a flow that was abandoned.
pub fn check_alive(meta: &FlowMeta, cont: &Continuation) {
    if !crate::drain::is_recorded(cont.flow) {
        env::panic_str(&format!("near-flow: flow `{}` ({}) was abandoned", meta.name, cont.flow));
    }
}

/// Refuses to start a flow while the contract drains flows, unless called
/// from a flow already in flight.
pub fn check_drain(meta: &FlowMeta) {
    if crate::drain::is_draining() && !in_flow() {
        env::panic_str(&format!(
            "near-flow: not starting flow `{}`: the contract is draining flows for an upgrade; retry shortly",
            meta.name
        ));
    }
}

fn return_outcome(outcome: &FlowOutcome) {
    env::value_return(borsh::to_vec(outcome).unwrap());
}

/// The resume receipt being finished, for reports of its gas use: its
/// continuation's step, flow and reservation.
#[derive(Clone, Copy)]
pub struct Reporting {
    step: u16,
    flow: u64,
    reserve: u64,
}

impl Reporting {
    pub fn of(cont: &Continuation) -> Self {
        Reporting { step: cont.step, flow: cont.flow, reserve: cont.reserve }
    }
}

/// The `__flow_note` receipt a flow ending here may still create, with its
/// static gas.
fn note_fees() -> u64 {
    receipt_fees(MAX_REPORT_NOTE * 2, 0) + config::NOTE_GAS.as_gas()
}

/// The end of a resume receipt: schedule the next call (returning its
/// finalizer), or report how the flow ended.
pub fn finish_resume(meta: &FlowMeta, result: StepResult, r: Reporting) {
    let outcome = match result {
        StepResult::Await { calls, next } => {
            return schedule_step(meta, calls, next, Some(r)).as_return().detach();
        }
        StepResult::Forward(p, exit) => {
            let trace_prefix = if TRACE {
                with_ended_step(|s| prefix(meta, &s.trace)).unwrap_or_default()
            } else {
                String::new()
            };
            let trace_prefix = borsh_bounded::BoundedString::truncating(&trace_prefix);
            let args = borsh::to_vec(&WrapArgs { exit, trace_prefix }).unwrap();
            // Built, but created only when dropped: still to come.
            let forward_gas = call_cost(&p, planned_forward().unwrap_or_default());
            let forward = build_forward(p);
            let children =
                forward_gas + receipt_fees(args.len() as u64, 1) + config::WRAP_GAS.as_gas() + note_fees();
            report_usage(meta, r, children, config::fees::RETURN);
            send_notes(meta, r.flow);
            return forward.then(own_call("__flow_wrap", args, config::WRAP_GAS, 0)).as_return().detach();
        }
        StepResult::Done(value, exit) => FlowOutcome::Done { value, exit },
        StepResult::Fail(msg, exit) => FlowOutcome::Failed { error: msg.into_bytes(), exit },
    };
    log_ended_step();
    let bytes = borsh::to_vec(&outcome).unwrap();
    report_usage(meta, r, note_fees(), return_cost(bytes.len()));
    send_notes(meta, r.flow);
    env::value_return(&bytes)
}

/// A finalizer: reads its resume step's result (re-routed through any
/// finalizers below), catches a panic, and passes the outcome up, or, if
/// outermost, reports it to the caller.
pub fn finalize(meta: &FlowMeta, args: FinalizeArgs) {
    if PROFILE {
        log_tag(meta, "finalize", args.step, "");
    }
    let outcome = match env::promise_result_checked(0, usize::MAX) {
        Ok(bytes) => FlowOutcome::try_from_slice(&bytes).ok(),
        Err(_) => None,
    };
    let outcome = match outcome {
        Some(o) => o,
        None => {
            // The step panicked and its changes were reverted. Compensation
            // lives in flow code, so there is nothing to undo here: release
            // the flow's locks and report the failure.
            crate::drain::end_flow(args.flow);
            if TRACE && !args.outermost {
                log_trace(format!(
                    "{}step {} panicked, locks released",
                    prefix(meta, &args.trace),
                    args.step
                ));
            }
            FlowOutcome::Failed {
                error: format!("near-flow: flow `{}` failed: step {} panicked", meta.name, args.step)
                    .into_bytes(),
                exit: PANICKED,
            }
        }
    };
    let bytes = borsh::to_vec(&outcome).unwrap();
    report_finalizer(meta, &args, bytes.len());
    if !args.outermost {
        return env::value_return(&bytes);
    }
    if TRACE {
        let p = prefix(meta, &args.trace);
        let line = match &outcome {
            FlowOutcome::Done { exit, .. } => format!("{p}ok: {}", meta.exit(*exit)),
            FlowOutcome::Failed { exit: PANICKED, error } => {
                let error = String::from_utf8_lossy(error);
                format!("{p}failed: {}, locks released", error.trim_start_matches("near-flow: "))
            }
            FlowOutcome::Failed { exit, .. } => format!("{p}failed: {}", meta.exit(*exit)),
        };
        log_trace(line);
    }
    match outcome {
        FlowOutcome::Done { value, .. } => env::value_return(&value),
        FlowOutcome::Failed { error, .. } => reject(&error).as_return().detach(),
    }
}

/// Logs a finalizer that used more than `report_gas_above_percent` percent of its
/// gas. All its code is near-flow's, so it logs directly.
/// `len`: the encoded outcome's length.
fn report_finalizer(meta: &FlowMeta, args: &FinalizeArgs, len: usize) {
    let used = env::used_gas().as_gas() + return_cost(len);
    // The outermost finalizer's reservation also holds `__flow_reject`'s.
    let reject = if args.outermost { receipt_fees(len as u64, 0) + config::REJECT_GAS.as_gas() } else { 0 };
    let room = env::prepaid_gas().as_gas().saturating_sub(reject);
    if let Some(line) = usage_report(meta, || format!("finalizer of step {}", args.step), used, room) {
        log_trace(format!("{}{line}", flow_prefix(meta, &args.trace, args.flow)));
    }
}

/// Body of the contract-wide `__flow_wrap`: turns a forwarded call's result
/// into a `FlowOutcome`.
pub fn wrap() {
    if PROFILE {
        env::log_str("near-flow-profile: - - wrap 0");
    }
    let args = env::input().and_then(|b| WrapArgs::try_from_slice(&b).ok());
    let (exit, trace_prefix) =
        args.map(|a| (a.exit, a.trace_prefix.into_inner())).unwrap_or((0, String::new()));
    let outcome = match env::promise_result_checked(0, usize::MAX) {
        Ok(value) => FlowOutcome::Done { value, exit },
        Err(_) => FlowOutcome::Failed { error: b"near-flow: the forwarded call reverted".to_vec(), exit },
    };
    if TRACE {
        let status = if matches!(outcome, FlowOutcome::Done { .. }) { "committed" } else { "reverted" };
        log_trace(format!("{trace_prefix}forwarded call {status}"));
    }
    return_outcome(&outcome);
}

/// Body of the contract-wide `__flow_reject`.
pub fn reject_now() -> ! {
    let input = env::input().unwrap_or_default();
    let message = String::from_utf8_lossy(&input);
    if TRACE {
        log_trace(format!("near-flow: rejecting: {message}"));
    }
    env::panic_str(&message)
}

/// Schedules a detached call (recorded by the tester). In flow code it gets
/// at least the gas profiled for its position in the step.
pub(crate) fn detach(p: Pending) {
    let setting = p.setting();
    // The plan is per call written in the step, the floor per call made, in
    // the order profiling saw them; the two differ when branches or loops
    // detach. So any detached call may ask for up to the step's largest plan.
    let planned = CURRENT_STEP.with(|s| {
        let mut s = s.borrow_mut();
        let s = s.as_mut()?;
        let index = s.detached_settings.len();
        s.detached_settings.push(setting);
        if !s.meta.checks_settings() {
            return None;
        }
        let plans = s.meta.gas.get(s.step as usize).map_or(&[][..], |g| g.detached);
        let floor = plans.get(index).copied().unwrap_or(0);
        let cap = plans.iter().copied().max().unwrap_or(0);
        Some((near_sdk::Gas::from_gas(floor), near_sdk::Gas::from_gas(cap)))
    });
    let p = match planned {
        // Never profiled (0), or an unprofiled flow: the call's own settings
        // apply.
        Some((floor, cap)) if cap > near_sdk::Gas::from_gas(0) => p.build_within(floor, cap),
        _ => p.build_in(None),
    };
    #[cfg(all(feature = "tester", not(target_arch = "wasm32")))]
    if crate::tester::active() {
        return crate::tester::record_detached(p);
    }
    let before = env::used_gas();
    p.detach();
    // Dropping it created the receipt: what that charged (static gas and
    // fees, of a promise near-sdk's builder built too) is measured, not
    // estimated.
    let cost = env::used_gas().saturating_sub(before).as_gas();
    CURRENT_STEP.with(|s| {
        if let Some(s) = s.borrow_mut().as_mut() {
            s.detached_gas += cost;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::over_threshold;

    #[test]
    fn the_report_threshold_is_exact() {
        assert_eq!(over_threshold(900, 1000, 90), None, "90% is not above 90");
        assert_eq!(over_threshold(901, 1000, 90), Some(90), "90.1% is");
        assert_eq!(over_threshold(1001, 1000, 100), Some(100));
        assert_eq!(over_threshold(5, 0, 90), Some(500), "no room left: any use is reported");
        assert_eq!(over_threshold(u64::MAX, u64::MAX, 100), None, "no overflow");
    }
}
