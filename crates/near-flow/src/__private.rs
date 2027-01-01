//! Support code for `#[near_flow::flow]`. Not a stable API.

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

#[cfg(not(target_arch = "wasm32"))]
pub use crate::budget;
pub use crate::call::Pending;
use crate::call::{Awaitable, Forwarded};
use crate::config;
use crate::config::costs::messages::MAX_LINE;
use crate::config::costs::tgas;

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
    /// flow first awaits).
    pub flow: u64,
    pub step: u16,
    /// The schema hash: the flow's code and this step's number.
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
    use crate::config::{fees, prices};

    pub use crate::config::costs::messages::{MAX_LINE, TRACE_ID_LEN};
    /// A label: the callee's account id, a space, its method cut to 64 bytes.
    pub const LABEL_LEN: usize = 64 + 1 + 64;

    /// [`super::ContinuationOf`] with every field bounded: `V` is the carried
    /// locals, `W` what the step awaits.
    pub type Continuation<V, W, const LABELS: usize, const NOTES: usize> = super::ContinuationOf<
        V,
        Caps<W>,
        BoundedString<TRACE_ID_LEN>,
        Labels<W, LABELS>,
        BoundedVec<BoundedString<MAX_LINE>, NOTES>,
    >;

    /// One result cap per call `W` makes.
    pub struct Caps<W>(pub Vec<u32>, pub PhantomData<W>);

    impl<W: Awaitable> MaxBorshSize for Caps<W> {
        const MAX_BORSH_SIZE: usize = 4 + 4 * W::MAX_CALLS;
        const BORSH_LAYOUT: u64 = borsh_bounded::layout("Caps", &[]);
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
        const BORSH_LAYOUT: u64 = borsh_bounded::layout("Labels", &[]);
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
        /// The same list without the references, `(A, (B, ()))`.
        type Owned: CarriedTypes;
        fn write_blobs<Wr: borsh::io::Write>(&self, w: &mut Wr) -> borsh::io::Result<()>;
    }

    /// [`CarriedList::Owned`]: what a continuation carries, as types.
    pub trait CarriedTypes {
        const MAX: usize;
        /// The carried types' layouts, in order: mixed into the
        /// continuation's schema, so a resume whose carried types changed
        /// refuses it before decoding them.
        const LAYOUT: u64;
    }

    impl CarriedTypes for () {
        const MAX: usize = 0;
        const LAYOUT: u64 = borsh_bounded::layout("carried", &[]);
    }

    impl<H: MaxBorshSize, T: CarriedTypes> CarriedTypes for (H, T) {
        const MAX: usize = 4usize.saturating_add(H::MAX_BORSH_SIZE).saturating_add(T::MAX);
        const LAYOUT: u64 = borsh_bounded::layout("", &[H::BORSH_LAYOUT, T::LAYOUT]);
    }

    impl CarriedList for () {
        const COUNT: usize = 0;
        type Owned = ();
        fn write_blobs<Wr: borsh::io::Write>(&self, _: &mut Wr) -> borsh::io::Result<()> {
            Ok(())
        }
    }

    impl<H: MaxBorshSize + BorshSerialize, T: CarriedList> CarriedList for (&H, T) {
        const COUNT: usize = 1 + T::COUNT;
        type Owned = (H, T::Owned);
        fn write_blobs<Wr: borsh::io::Write>(&self, w: &mut Wr) -> borsh::io::Result<()> {
            borsh::to_vec(self.0)?.serialize(w)?;
            self.1.write_blobs(w)
        }
    }

    impl<L: CarriedList> MaxBorshSize for Carried<L> {
        const MAX_BORSH_SIZE: usize = Vars::<L::Owned>::MAX_BORSH_SIZE;
        const BORSH_LAYOUT: u64 = <L::Owned as CarriedTypes>::LAYOUT;
    }

    impl<L: CarriedList> BorshSerialize for Carried<L> {
        fn serialize<Wr: borsh::io::Write>(&self, w: &mut Wr) -> borsh::io::Result<()> {
            (L::COUNT as u32).serialize(w)?;
            self.0.write_blobs(w)
        }
    }

    /// [`Carried`] by type: the `vars` of a continuation's bound.
    pub struct Vars<T>(PhantomData<T>);

    impl<T: CarriedTypes> MaxBorshSize for Vars<T> {
        const MAX_BORSH_SIZE: usize = 4usize.saturating_add(T::MAX);
        const BORSH_LAYOUT: u64 = T::LAYOUT;
    }

    /// Fails the build when the continuation an `.await` writes could be
    /// longer than the cap.
    pub fn fits<W: Awaitable, L: CarriedList, const LABELS: usize, const NOTES: usize, const CAP: usize>(
        _: &W,
        _: &L,
    ) {
        const {
            assert!(
                <Continuation<Carried<L>, W, LABELS, NOTES> as MaxBorshSize>::MAX_BORSH_SIZE <= CAP,
                "near-flow: what this `.await` carries can be longer than the continuation's cap \
                 (`#[flow(max_continuation_len = ..)]`): carry smaller values, or lower the bounds in their types"
            )
        };
    }

    /// The types an `.await` carries, bound where it awaits and read, by the
    /// gas plan, anywhere in the step function.
    pub struct CarriedWitness<T>(PhantomData<fn() -> T>);

    impl<T> CarriedWitness<T> {
        #[allow(clippy::new_without_default)]
        pub fn new() -> Self {
            CarriedWitness(PhantomData)
        }

        pub fn bind<L: CarriedList<Owned = T>>(&self, _: &L) {}
    }

    impl<T: CarriedTypes> CarriedWitness<T> {
        /// The layout of what this `.await` carries ([`CarriedTypes::LAYOUT`]).
        pub fn layout(&self) -> u64 {
            T::LAYOUT
        }
    }

    /// One size the gas plan charges: at most `len` bytes, for `send` gas in
    /// the receipt sending it (or the callee, for a result) and `recv` in the
    /// receipt that receives it.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Size {
        pub len: u64,
        pub send: u64,
        pub recv: u64,
    }

    impl Size {
        /// The same size at `len` bytes, if that is fewer: its prices per
        /// byte kept.
        fn at_most(self, len: u64) -> Size {
            if len >= self.len {
                return self;
            }
            let per_byte = |gas: u64| gas / self.len * len;
            Size { len, send: per_byte(self.send), recv: per_byte(self.recv) }
        }
    }

    /// An `.await`'s sizes (its continuation, then arguments and result per
    /// call; a `join_all`'s calls share one pair) with every argument
    /// at 0: what the entry charges them before step 0 runs, since each
    /// `.await` in the entry's receipt checks the budget again with its own.
    pub fn without_args(sizes: &mut [Size]) {
        for args in sizes.iter_mut().skip(1).step_by(2) {
            *args = Size::default();
        }
    }

    /// An `.await`'s sizes (see [`without_args`]) with each call's arguments
    /// at what it actually sends, where it's known (not for a promise
    /// near-sdk's builder built): a `join_all`'s shared pair at the
    /// longest of its calls'.
    pub fn actual_args(sizes: &mut [Size], calls: &[super::Pending]) {
        let pairs = (sizes.len() - 1) / 2;
        let mut longest: Vec<Option<u64>> = vec![Some(0); pairs];
        for (i, call) in calls.iter().enumerate() {
            let slot = &mut longest[i.min(pairs - 1)];
            *slot = match (*slot, call.args_len()) {
                (Some(l), Some(len)) => Some(l.max(len as u64)),
                _ => None,
            };
        }
        for (pair, len) in longest.into_iter().enumerate() {
            if let Some(len) = len {
                let args = &mut sizes[1 + 2 * pair];
                *args = args.at_most(len);
            }
        }
    }

    /// A continuation of `len` bytes, `vars` of them carried locals and the
    /// rest (trace id, labels, notes) text.
    fn continuation_size(len: u64, vars: u64) -> Size {
        let text = len.saturating_sub(vars);
        Size {
            len,
            send: vars
                .saturating_mul(prices::CARRIED_SEND_BYTE)
                .saturating_add(text.saturating_mul(prices::TEXT_SEND_BYTE)),
            recv: vars
                .saturating_mul(prices::CARRIED_RECV_BYTE)
                .saturating_add(text.saturating_mul(prices::TEXT_RECV_BYTE)),
        }
    }

    /// A continuation at its type's bound. Labels travel only with the
    /// `trace` feature.
    pub fn continuation<W: Awaitable, T: CarriedTypes, const LABELS: usize, const NOTES: usize>(
        _: &super::Witness<W>,
        _: &CarriedWitness<T>,
    ) -> Size {
        let len = if super::TRACE {
            <Continuation<Vars<T>, W, LABELS, NOTES> as MaxBorshSize>::MAX_BORSH_SIZE
        } else {
            <Continuation<Vars<T>, W, 0, NOTES> as MaxBorshSize>::MAX_BORSH_SIZE
        } as u64;
        continuation_size(len, <Vars<T> as MaxBorshSize>::MAX_BORSH_SIZE as u64)
    }

    /// A continuation carrying a `#[flow(unbounded)]` local: its cap, every
    /// byte priced as a carried local's.
    pub fn unbounded_continuation(cap: usize) -> Size {
        continuation_size(cap as u64, cap as u64)
    }

    /// What `#[near_flow::ext]` derives from an interface method's signature.
    #[derive(Clone, Copy, Debug, Default)]
    pub struct CallBounds {
        /// The encoded arguments' bound, when every argument type has one.
        pub args: Option<usize>,
        pub borsh_args: bool,
        /// The result's bound, when its type has one.
        pub result: Option<usize>,
        pub borsh_result: bool,
        /// The method's `#[max_result_len(..)]`.
        pub result_cap: Option<usize>,
    }

    /// A call's arguments: at their types' bound, else at the contract's cap.
    /// `ext` is `None` where the gas plan can't see which method is called.
    pub fn args(ext: Option<CallBounds>, contract_cap: usize) -> Size {
        let ext = ext.unwrap_or_default();
        let len = ext.args.map_or(contract_cap, |b| b.min(contract_cap)) as u64;
        let price = if ext.borsh_args { prices::BORSH_ARG_BYTE } else { prices::JSON_ARG_BYTE };
        Size { len, send: len.saturating_mul(price), recv: 0 }
    }

    /// A call's result: at its cap (the method's, else the contract's), or
    /// its type's bound if smaller. The callee pays to return it; the
    /// resume, to decode it. A call can only lower it.
    pub fn result(ext: Option<CallBounds>, contract_cap: usize) -> Size {
        let ext = ext.unwrap_or_default();
        let cap = ext.result_cap.unwrap_or(contract_cap);
        let len = ext.result.map_or(cap, |b| b.min(cap)) as u64;
        let price = if ext.borsh_result { prices::BORSH_DECODE_BYTE } else { prices::JSON_DECODE_BYTE };
        Size { len, send: len.saturating_mul(prices::RESULT_SEND_BYTE), recv: len.saturating_mul(price) }
    }

    /// A `FlowOutcome`'s bytes besides its value: the variant, the value's
    /// length and the exit.
    pub const OUTCOME_HEADER: usize = 1 + 4 + 2;

    /// The flow's outcome, which every finalizer above the step that ends it
    /// passes on: the flow's result (JSON, or a forwarded call's in either
    /// encoding) at its type's bound, else at the contract's result cap; or
    /// its error, cut to a trace line. `send` is the step encoding and
    /// returning it, or the forwarded callee returning it; `recv`, each
    /// receipt passing it on.
    pub fn outcome(json: Option<usize>, borsh: Option<usize>, cap: usize) -> Size {
        let value = json.map_or(cap, |j| j.max(borsh.unwrap_or(0)));
        let len = (OUTCOME_HEADER + value.max(MAX_LINE)) as u64;
        Size {
            len,
            send: len.saturating_mul(prices::OUTCOME_SEND_BYTE),
            recv: len.saturating_mul(prices::OUTCOME_PASS_BYTE),
        }
    }

    /// A flow's parameters, which its entry decodes: at `actual`, their
    /// length in the entry, or at their bound ([`json_object`]), else at the
    /// contract's argument cap.
    pub fn params(json: Option<usize>, cap: usize, actual: Option<u64>) -> Size {
        let bound = json.unwrap_or(cap) as u64;
        let len = actual.map_or(bound, |actual| actual.min(bound));
        Size { len, send: 0, recv: len.saturating_mul(prices::JSON_DECODE_BYTE) }
    }

    /// The contract's state at `len` bytes, plus `headroom` percent for
    /// growth while the flow is in flight (ADR 0002, C). `send` is reading
    /// its length, which every receipt does to plan the next; `recv`,
    /// loading it, in a receipt that uses `self`.
    pub fn state(len: u64, headroom: u8) -> Size {
        let grown = len.saturating_add(len.saturating_mul(u64::from(headroom)) / 100);
        Size {
            len: grown,
            send: fees::STATE_READ.saturating_add(len.saturating_mul(prices::STATE_LEN_BYTE)),
            recv: fees::STATE_READ.saturating_add(grown.saturating_mul(prices::STATE_BYTE)),
        }
    }

    /// Picks a type's bound when it has one, by autoref: `(&Probe::<T>::NEW).json_bound()`.
    pub struct Probe<T: ?Sized>(PhantomData<fn() -> PhantomData<T>>);

    impl<T: ?Sized> Probe<T> {
        pub const NEW: Self = Probe(PhantomData);
    }

    pub trait JsonBound {
        fn json_bound(&self) -> Option<usize>;
    }

    impl<T: borsh_bounded::MaxJsonLen + ?Sized> JsonBound for Probe<T> {
        fn json_bound(&self) -> Option<usize> {
            Some(T::MAX_JSON_LEN)
        }
    }

    pub trait NoJsonBound {
        fn json_bound(&self) -> Option<usize> {
            None
        }
    }

    impl<T: ?Sized> NoJsonBound for &Probe<T> {}

    pub trait BorshBound {
        fn borsh_bound(&self) -> Option<usize>;
    }

    impl<T: MaxBorshSize + ?Sized> BorshBound for Probe<T> {
        fn borsh_bound(&self) -> Option<usize> {
            Some(T::MAX_BORSH_SIZE)
        }
    }

    pub trait NoBorshBound {
        fn borsh_bound(&self) -> Option<usize> {
            None
        }
    }

    impl<T: ?Sized> NoBorshBound for &Probe<T> {}

    /// `{"a":..,"b":..}`: `fields` are each name's JSON length plus its
    /// value's bound; `None` if a value has none.
    pub fn json_object(fields: &[Option<usize>]) -> Option<usize> {
        let fields: Vec<usize> = fields.iter().copied().collect::<Option<_>>()?;
        Some(borsh_bounded::__private::delimited(&fields))
    }

    /// Borsh arguments: the fields' encodings, back to back; `None` if one
    /// has no bound.
    pub fn borsh_fields(fields: &[Option<usize>]) -> Option<usize> {
        let fields: Vec<usize> = fields.iter().copied().collect::<Option<_>>()?;
        Some(borsh_bounded::__private::sum(&fields))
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
    /// The longest result passed on: the flow's outcome as its budget
    /// charged it.
    pub max_len: u32,
    /// Trace line prefix (`trace` feature only).
    pub trace_prefix: borsh_bounded::BoundedString<MAX_LINE>,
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
    /// The call succeeded and returned these bytes.
    Successful(Vec<u8>),
    /// The call failed.
    Failed,
    /// The call's result was longer than its cap; this is its length.
    TooLong(usize),
}

/// How a generated step function exits.
pub enum Exit<R> {
    Return(R, u16),
    Await {
        calls: Vec<Pending>,
        next: Continuation,
        passing: Passing,
    },
    Forward(Pending, u16),
    /// The flow fails here, with its message.
    Fail(String, u16),
}

/// A step's result with the flow's success value still typed.
pub enum Outcome<T> {
    Await { calls: Vec<Pending>, next: Continuation, passing: Passing },
    Forward(Pending, u16),
    Done(T, u16),
    Fail(String, u16),
}

/// A step's result with the success value encoded (JSON).
pub enum StepResult {
    Await { calls: Vec<Pending>, next: Continuation, passing: Passing },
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
            Exit::Await { calls, next, passing } => Outcome::Await { calls, next, passing },
            Exit::Forward(p, exit) => Outcome::Forward(p, exit),
            Exit::Fail(msg, exit) => Outcome::Fail(msg, exit),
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
            Outcome::Await { calls, next, passing } => StepResult::Await { calls, next, passing },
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
/// #[near_flow::flow]
/// #[near]
/// impl C {
///     pub async fn f(&mut self) -> Res<u64> {
///         Err("e".into())
///     }
/// }
/// ```
pub struct ResultReturnMustBeSpelledOut;

/// A contract with no recorded or declared code size is warned that the
/// contract-wide receipts' defaults are for the protocol's largest contract:
///
/// ```compile_fail
/// #![deny(deprecated)]
/// use near_sdk::{near, PanicOnDefault};
///
/// #[near(contract_state)]
/// #[derive(PanicOnDefault)]
/// pub struct C {}
///
/// #[near_flow::flow(unprofiled)]
/// #[near]
/// impl C {
///     pub async fn f(&mut self) -> u64 {
///         1
///     }
/// }
/// ```
///
/// Declaring its largest size, `max_code_size`, silences it:
///
/// ```
/// #![deny(deprecated)]
/// use near_sdk::{near, PanicOnDefault};
///
/// #[near(contract_state)]
/// #[derive(PanicOnDefault)]
/// pub struct C {}
///
/// #[near_flow::flow(unprofiled, max_code_size = 300_000)]
/// #[near]
/// impl C {
///     pub async fn f(&mut self) -> u64 {
///         1
///     }
/// }
/// ```
pub struct CodeSizeWarning;

/// Doctests of what `#[flow]` refuses, or warns of, at compile time.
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
/// #[near_flow::flow(unprofiled, max_code_size = 300_000, warn_prepaid_gas_above = Gas::from_tgas(1000))]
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
/// #[near_flow::flow(unprofiled, max_code_size = 300_000, warn_prepaid_gas_above = Gas::from_tgas(1))]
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
/// #[near_flow::flow]
/// #[near]
/// impl C {
///     #[flow(unprofiled, min_prepaid_gas = Gas::from_tgas(600))]
///     pub async fn f(&mut self) -> u64 {
///         1
///     }
/// }
/// ```
///
/// A bound written as a constant that is 0 doesn't compile, as a literal 0
/// doesn't: a loop's,
///
/// ```compile_fail,E0080
/// use near_flow::prelude::*;
/// use near_sdk::{near, AccountId, Gas, PanicOnDefault};
///
/// #[near_flow::ext(ext_svc)]
/// pub trait Svc {
///     fn go(&self);
/// }
///
/// const MAX: u32 = 0;
///
/// #[near(contract_state)]
/// #[derive(PanicOnDefault)]
/// pub struct C {}
///
/// #[near_flow::flow(unprofiled, max_code_size = 300_000)]
/// #[near]
/// impl C {
///     pub async fn f(&mut self, svc: AccountId) -> u64 {
///         #[max_iterations(MAX)]
///         loop {
///             ext_svc::ext_awaitable(svc.clone()).go().reserve_gas(Gas::from_tgas(5)).await;
///         }
///         1
///     }
/// }
/// # fn main() {}
/// ```
///
/// and a `join_all`'s:
///
/// ```compile_fail,E0080
/// use near_flow::prelude::*;
/// use near_sdk::{near, AccountId, Gas, PanicOnDefault};
///
/// #[near_flow::ext(ext_svc)]
/// pub trait Svc {
///     fn go(&self);
/// }
///
/// const MAX: usize = 0;
///
/// #[near(contract_state)]
/// #[derive(PanicOnDefault)]
/// pub struct C {}
///
/// #[near_flow::flow(unprofiled, max_code_size = 300_000)]
/// #[near]
/// impl C {
///     pub async fn f(&mut self, svc: AccountId, keys: BoundedVec<u64, MAX>) {
///         let _ = join_all::<MAX, _>(keys.map(|_| {
///             ext_svc::ext_awaitable(svc.clone()).go().reserve_gas(Gas::from_tgas(5))
///         }))
///         .await;
///     }
/// }
/// # fn main() {}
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

/// A gas figure of a flow's plan, which `flow-gas.lock` decides. A
/// profiling build keeps it in memory, with no zero byte, and reads it with
/// a volatile load, so that no value changes the Wasm's code or size: the
/// gas it measures doesn't depend on the bounds it is measuring for. Any
/// other build holds the number itself.
#[derive(Clone, Copy)]
pub struct Planned(#[cfg(feature = "profile")] [u8; PLANNED_LEN], #[cfg(not(feature = "profile"))] u64);

/// Seven bits a byte, the eighth set, so that no byte is zero: the Wasm
/// optimizer splits data around runs of zero bytes, which would make the
/// data's size depend on the values in it.
#[cfg(feature = "profile")]
const PLANNED_LEN: usize = 10;

impl Planned {
    pub const fn new(gas: u64) -> Planned {
        #[cfg(feature = "profile")]
        {
            let mut bytes = [0u8; PLANNED_LEN];
            let mut i = 0;
            while i < PLANNED_LEN {
                bytes[i] = 0x80 | ((gas >> (7 * i)) & 0x7f) as u8;
                i += 1;
            }
            Planned(bytes)
        }
        #[cfg(not(feature = "profile"))]
        Planned(gas)
    }

    #[inline(always)]
    pub fn get(&self) -> u64 {
        #[cfg(feature = "profile")]
        return planned_value(self);
        #[cfg(not(feature = "profile"))]
        self.0
    }
}

/// One copy, called from every read, to keep the profiling build close to
/// the release's size.
#[cfg(feature = "profile")]
#[inline(never)]
fn planned_value(p: &Planned) -> u64 {
    // SAFETY: a reference is valid for reads.
    let bytes = unsafe { core::ptr::read_volatile(&p.0) };
    let mut gas = 0u64;
    for (i, b) in bytes.iter().enumerate() {
        gas |= u64::from(b & 0x7f) << (7 * i);
    }
    gas
}

/// Gas for the receipts of one step, in gas units. Step 0 is the entry.
pub struct StepGas {
    /// Static gas of the finalizer after it (plus `ContractMeta::reject_cost`
    /// when outermost).
    pub finalize: Planned,
    /// Minimum static gas of each awaited call the step resumes from; `None`
    /// for one never profiled, which is built with its own settings. This
    /// and `detached` and `forward` are empty in a profiling build, which
    /// enforces no call's bound.
    pub calls: &'static [Option<u64>],
    /// Minimum static gas of each call the step's receipt detaches.
    pub detached: &'static [Option<u64>],
    /// Minimum static gas of a call the step's receipt forwards to.
    pub forward: Option<u64>,
    /// Per awaited call, the depth its plan reserves (ADR 0010); empty if
    /// none does, and in a profiling build.
    pub depths: &'static [u32],
    /// Per awaited call that reserves a depth, the gas a level burns
    /// outside the flow's minimum.
    pub levels: &'static [Option<u64>],
    /// The step's layout hash, which `flow-gas.lock` records.
    pub layout: u64,
}

/// How a receipt passes the gas it doesn't hold back down to calls that
/// reserve a depth (ADR 0010).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Passing {
    /// The flow's minimum, with its parameters and its calls' arguments at
    /// their bounds: what each level of a recursion holds back.
    pub minimum: u64,
    /// What the receipts after this one reserve for depth calls: the
    /// resume receipt's weight.
    pub ahead: u64,
}

/// What every flow of one `#[flow]` block shares.
pub struct ContractMeta {
    /// The contract crate's package name (`profile` feature only; empty
    /// otherwise).
    pub package: &'static str,
    /// A receipt using more than this percentage of its reservation is
    /// reported (`#[flow(report_gas_above_percent = ..)]`).
    pub report_gas_above_percent: u8,
    /// The most calls an `.await` labels, and notes a continuation carries
    /// (`#[flow(trace_labels = .., trace_notes = ..)]`).
    pub trace_labels: u8,
    pub trace_notes: u8,
    /// `#[flow(max_args_len = ..)]`.
    pub max_args_len: usize,
    /// The contract-wide receipts: their static gas, and what creating one
    /// costs its creator, that gas included (`__flow_wrap`'s with its wait
    /// for the forwarded call).
    pub note_gas: Planned,
    pub note_cost: Planned,
    pub reject_gas: Planned,
    pub reject_cost: Planned,
    pub wrap_gas: Planned,
    pub wrap_cost: Planned,
}

/// Static description of one flow.
pub struct FlowMeta {
    pub name: &'static str,
    pub contract: &'static ContractMeta,
    /// Per step (index 0, the entry, is unused).
    pub gas: &'static [StepGas],
    pub resume_method: &'static str,
    pub finalize_method: &'static str,
    /// The schema hash of each step.
    pub schemas: &'static [[u8; 8]],
    /// Where the flow is declared (`file:line`).
    pub entry: &'static str,
    /// Per step: the `.await` it resumes from (empty for step 0 and joins).
    pub steps: &'static [&'static str],
    /// Exit points: (kind, `file:line`), indexed by `FlowOutcome`'s `exit`.
    pub exits: &'static [(&'static str, &'static str)],
    /// Bounded loops: what each is, and where, indexed as the step code
    /// passes them to [`trace_bound`].
    pub bounds: &'static [&'static str],
    /// `#[flow(unprofiled)]` (ADR 0007): planned from the defaults, calls
    /// are built with their own settings, unchecked, resume receipts share
    /// unused gas with them, and nothing is logged for profiling.
    pub unprofiled: bool,
    /// The flow's outcome, as [`bound::outcome`] charges it.
    pub outcome: fn() -> bound::Size,
}

impl FlowMeta {
    /// The static gas planned for call `i` that `next` resumes from,
    /// returning its result included: `None` when the flow is unprofiled or
    /// the call was never profiled, so its settings apply unchecked.
    pub(crate) fn planned_call(&self, next: &Continuation, i: usize) -> Option<near_sdk::Gas> {
        let g = self.gas.get(next.step as usize)?;
        let bound = self.enforced(g.calls.get(i).copied().flatten())?;
        Some(planned_call_gas(bound, next, i))
    }

    /// The NEP-264 weight call `i` awaited into `next` gets when it
    /// reserves a depth: the `N + 1` levels it reserves, each the flow's
    /// minimum and what the level burns outside it (ADR 0010). 0 when it
    /// reserves none, or the flow is unprofiled and passes nothing down.
    /// More than its plan recorded is a depth profiling didn't see.
    pub(crate) fn depth_weight(&self, next: &Continuation, i: usize, p: &Pending, minimum: u64) -> u64 {
        let depth = p.depth();
        if depth == 0 || self.unprofiled {
            return 0;
        }
        let g = self.gas.get(next.step as usize);
        let planned = g.and_then(|g| g.depths.get(i)).copied().unwrap_or(0);
        if !PROFILE && depth > planned {
            env::panic_str(&format!(
                "near-flow: flow `{}`: the call to {} reserves a depth of {depth}, but its plan reserves {planned}: \
                 run `cargo near-flow profile`",
                self.name,
                p.label()
            ));
        }
        let level = g.and_then(|g| g.levels.get(i)).copied().flatten().unwrap_or(0);
        u64::from(depth + 1).saturating_mul(minimum.saturating_add(level))
    }

    /// The static gas planned for `step`'s forwarded call, as
    /// [`FlowMeta::planned_call`].
    /// Returning the flow's outcome is included.
    pub(crate) fn planned_forward(&self, step: u16) -> Option<near_sdk::Gas> {
        let bound = self.enforced(self.gas.get(step as usize)?.forward)?;
        Some(near_sdk::Gas::from_gas(bound.saturating_add((self.outcome)().send)))
    }

    /// The profiled `bound` a call is built within, rather than with its own
    /// settings: `None` when it was never profiled, or the flow is
    /// unprofiled. A profiling build observes settings rather than enforcing
    /// the bounds it is replacing.
    fn enforced(&self, bound: Option<u64>) -> Option<u64> {
        bound.filter(|_| !self.unprofiled && !PROFILE)
    }

    /// Whether this flow's receipts log profiling tags: an unprofiled flow
    /// has no lockfile bounds to write, and `--check` would fail on them.
    fn profiles(&self) -> bool {
        PROFILE && !self.unprofiled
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

    /// The schema a continuation into `step` carries: the step's code hash,
    /// mixed with the layout of what it carries with a bound.
    pub fn schema(&self, step: u16, layout: u64) -> [u8; 8] {
        let code =
            *self.schemas.get(step as usize).unwrap_or_else(|| env::panic_str("near-flow: unknown step"));
        borsh_bounded::layout("schema", &[u64::from_le_bytes(code), layout]).to_le_bytes()
    }

    /// The continuation for `step`, whose resume receipt gets `reserve` gas.
    /// The flow gets an id now if it has none, and is recorded as in flight.
    pub fn continuation(
        &'static self,
        step: u16,
        layout: u64,
        vars: Vec<Vec<u8>>,
        calls: CallsMeta,
        reserve: u64,
    ) -> Continuation {
        let flow = current_flow_or_allocate();
        crate::drain::record_step(flow, self.name);
        let mut labels = calls.labels;
        cap_strings(&mut labels, self.contract.trace_labels, bound::LABEL_LEN);
        let (notes, dropped_notes) = self.cap_notes(take_notes());
        Continuation {
            flow,
            step,
            reserve,
            schema: self.schema(step, layout),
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
        let dropped = cap_strings(&mut notes, self.contract.trace_notes, MAX_LINE);
        (notes, dropped.min(u16::MAX as usize) as u16)
    }

    /// The `.await` into `step`: its continuation, which must fit the
    /// `planned` size its budget charged (a local carried without a bound
    /// can be over it, as can one whose `MaxBorshSize` under-counts).
    #[allow(clippy::too_many_arguments)]
    pub fn await_exit<R>(
        &'static self,
        step: u16,
        layout: u64,
        vars: Vec<Vec<u8>>,
        calls_meta: CallsMeta,
        reserve: u64,
        passing: Passing,
        calls: Vec<Pending>,
        planned: bound::Size,
    ) -> Exit<R> {
        let next = self.continuation(step, layout, vars, calls_meta, reserve);
        // A report of this receipt's gas may still join the notes.
        let room = if next.notes.len() < self.contract.trace_notes as usize {
            4 + MAX_REPORT_NOTE as usize
        } else {
            0
        };
        let len = (borsh::object_length(&next).unwrap_or(usize::MAX).saturating_add(room)) as u64;
        if len > planned.len {
            env::panic_str(&format!(
                "near-flow: flow `{}`: what it carries into step {step} is {len} bytes, over the {} its budget \
                 charged (`#[flow(max_continuation_len = ..)]`)",
                self.name, planned.len
            ));
        }
        Exit::Await { calls, next, passing }
    }

    /// The exit at `index`, as `kind at file:line`.
    pub fn exit(&self, index: u16) -> String {
        match self.exits.get(index as usize) {
            Some((kind, loc)) => format!("{kind} at {loc}"),
            None => "unknown exit".to_owned(),
        }
    }
}

/// The contract's state, as a step function sees it: borrowed from the entry
/// method (which near-sdk loaded it for) or the tester, or, in a resume
/// receipt, read from storage only when a segment that uses `self` runs, and
/// then written back when the receipt's steps end.
pub enum State<'a, C> {
    Borrowed(&'a mut C),
    Lazy(Option<C>),
}

impl<C: near_sdk::state::ContractState + BorshDeserialize + Default> State<'_, C> {
    pub fn get(&mut self) -> &mut C {
        match self {
            State::Borrowed(c) => c,
            // As near-sdk loads it for a `&mut self` method.
            State::Lazy(c) => c.get_or_insert_with(|| C::state_read().unwrap_or_default()),
        }
    }
}

impl<C: near_sdk::state::ContractState + BorshSerialize> State<'_, C> {
    /// Writes a state this receipt read back, as near-sdk does after a
    /// `&mut self` method.
    pub fn save(self) {
        if let State::Lazy(Some(c)) = self {
            c.state_write();
        }
    }
}

/// Function pointers into one flow's generated code, for the runtime and for
/// the tester.
pub struct FlowHandle<C> {
    pub meta: &'static FlowMeta,
    pub resume: fn(&mut State<'_, C>, Continuation, Vec<RawResult>) -> StepResult,
}

impl<C> Clone for FlowHandle<C> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<C> Copy for FlowHandle<C> {}

// ---------------------------------------------------------------------------
// Carried locals
// ---------------------------------------------------------------------------

/// Carries the (inferred) type of a carried local from the step where it is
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
        let bytes = bytes.unwrap_or_else(|| env::panic_str("near-flow: missing carried local"));
        T::try_from_slice(&bytes)
            .unwrap_or_else(|_| env::panic_str("near-flow: failed to decode carried local"))
    }
}

/// Serializes a carried local and forgets it: it continues to exist only in
/// the continuation (and is dropped when the next step restores and ends it).
/// Also a local marked `#[flow(unbounded)]`.
pub fn stash<T: BorshSerialize>(value: T) -> Vec<u8> {
    let bytes = borsh::to_vec(&value)
        .unwrap_or_else(|_| env::panic_str("near-flow: failed to serialize carried local"));
    std::mem::forget(value);
    bytes
}

/// [`stash`] for a local carried across an `.await`, which needs a bound.
pub fn stash_carried<T: BorshSerialize + borsh_bounded::MaxBorshSize>(value: T) -> Vec<u8> {
    stash(value)
}

/// The gas plan reserves for `N` calls at this `.await`.
pub fn check_calls<const N: usize, A: Awaitable>(_: &A) {
    const {
        assert!(
            A::CALLS == N,
            "near-flow: this `.await` makes calls its gas plan can't see: write `join_all::<N, _>(..)` \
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

/// Per-call data of an `.await` that travels in the continuation.
pub struct CallsMeta {
    pub caps: Vec<u32>,
    pub labels: Vec<String>,
}

/// The calls an `.await` schedules. `planned` is the sizes its budget
/// charged: the continuation, then each call's arguments and result (one
/// pair for all the calls of a `join_all`). Each is a ceiling: arguments
/// over theirs fail the flow, and a result is read at most at its own.
/// The calls an `.await` waits for.
pub fn pending_calls<A: Awaitable>(a: A) -> Vec<Pending> {
    let mut calls = Vec::new();
    a.into_pending(&mut calls);
    calls
}

pub fn await_calls(
    calls: Vec<Pending>,
    planned: &[bound::Size],
    meta: &FlowMeta,
) -> (Vec<Pending>, CallsMeta) {
    // `[arguments, result]` per call; a `join_all`'s calls share one.
    let (pairs, _) = planned[1..].as_chunks::<2>();
    let charged = |i: usize| pairs[i.min(pairs.len() - 1)].map(|s| s.len as usize);
    for (i, p) in calls.iter().enumerate() {
        check_args(p, meta, charged(i)[0]);
    }
    let caps = calls
        .iter()
        .enumerate()
        .map(|(i, p)| u32::try_from(p.result_cap(charged(i)[1])).unwrap_or(u32::MAX))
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
    // Whether a flow's step has run in this receipt: at most one may.
    static FLOW_RAN: Cell<bool> = const { Cell::new(false) };
}

struct StepState {
    meta: &'static FlowMeta,
    step: u16,
    trace: String,
    /// The step's own `reserve_gas!`s, summed, and `exact_gas!`s, for
    /// profiling.
    reserve: u64,
    exact: Option<u64>,
    /// How many calls the step detached so far.
    detached: usize,
    /// What each of them asks for (profiling builds only).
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
pub(crate) fn current_flow() -> u64 {
    CURRENT_FLOW.with(Cell::get).unwrap_or(0)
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

/// Forgets the flow state of the receipt before: the tester runs simulated
/// receipts one after another on one thread, and a native test may go on
/// after catching a step's panic.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn new_receipt() {
    CURRENT_FLOW.with(|c| c.set(None));
    CURRENT_TRACE.with(|t| t.borrow_mut().clear());
    FLOW_RAN.with(|r| r.set(false));
    CURRENT_STEP.with(|s| *s.borrow_mut() = None);
    ENDED_STEP.with(|s| *s.borrow_mut() = None);
}

/// Held while a step runs. On chain a panic ends the receipt; a native test
/// outside the tester may catch it and go on, so an unwinding step forgets
/// its flow state there. (The tester resets it per simulated receipt.)
pub struct StepGuard;

#[cfg(not(target_arch = "wasm32"))]
impl Drop for StepGuard {
    fn drop(&mut self) {
        if std::thread::panicking() && !receipts_known() {
            new_receipt();
        }
    }
}

/// Whether receipts are known to end between steps: on chain, and in the
/// tester's simulated receipts. A native build outside the tester has
/// neither, so it takes each step as its own receipt.
fn receipts_known() -> bool {
    cfg!(target_arch = "wasm32") || tester_active()
}

fn leave_flow() {
    if !receipts_known() {
        FLOW_RAN.with(|r| r.set(false));
    }
    CURRENT_FLOW.with(|c| c.set(None));
    if TRACE {
        CURRENT_TRACE.with(|t| t.borrow_mut().clear());
    }
}

/// Called at the start of every step with its continuation. A receipt runs
/// at most one flow: each receipt then holds one flow's calls, and its own
/// gas plan (ADR 0008).
pub fn begin_step(meta: &'static FlowMeta, cont: &Continuation) {
    if FLOW_RAN.with(|r| r.replace(true)) {
        env::panic_str(&format!(
            "near-flow: flow `{}` was started where another flow runs; a receipt runs one flow. Start it with \
             an awaited call to this contract, or move what the flows share into a plain method",
            meta.name
        ));
    }
    CURRENT_FLOW.with(|c| c.set(Some(cont.flow)));
    if TRACE {
        CURRENT_TRACE.with(|t| t.borrow_mut().clone_from(&cont.trace));
    }
    CURRENT_STEP.with(|s| {
        *s.borrow_mut() = Some(StepState {
            meta,
            step: cont.step,
            trace: cont.trace.clone(),
            reserve: 0,
            exact: None,
            detached: 0,
            detached_settings: Vec::new(),
            detached_gas: 0,
        })
    });
}

/// Called after every step: when the flow ends (`Ok`, `Err`, forward), its
/// in-flight record is dropped.
pub fn end_step<T>(outcome: &Outcome<T>) {
    if outcome.ends_flow() {
        crate::drain::end_flow(current_flow());
    }
    let ended = CURRENT_STEP.with(|s| s.borrow_mut().take());
    ENDED_STEP.with(|s| *s.borrow_mut() = ended);
    leave_flow();
}

// ---------------------------------------------------------------------------
// Debug tracing
// ---------------------------------------------------------------------------

/// Whether near-flow was built with its `profile` feature.
pub const PROFILE: bool = cfg!(feature = "profile");

fn log_tag(meta: &FlowMeta, kind: &str, step: u16, fields: &str) {
    if !meta.profiles() {
        return;
    }
    env::log_str(&format!(
        "near-flow-profile: {} {} {kind} {step}{fields}",
        meta.contract.package, meta.name
    ));
}

fn log_step_tag(meta: &FlowMeta, kind: &str, step: u16) {
    if !meta.profiles() {
        return;
    }
    let layout = meta.gas.get(step as usize).map_or(0, |g| g.layout);
    log_tag(meta, kind, step, &format!(" layout={layout:016x}"));
}

/// Whether a step gas setting (`reserve_gas!`, `exact_gas!`) is recorded:
/// only profiling reads one, so its value is evaluated only then. Outside
/// flow code there is no step for it: a plain method two flows share may be
/// called by a transaction too.
pub fn records_step_setting() -> bool {
    PROFILE && CURRENT_STEP.with(|s| s.borrow().is_some())
}

fn with_step(f: impl FnOnce(&mut StepState)) {
    CURRENT_STEP.with(|s| s.borrow_mut().as_mut().map(f));
}

/// `reserve_gas!`: floors add up.
pub fn step_reserve_gas(gas: near_sdk::Gas) {
    with_step(|s| s.reserve = s.reserve.saturating_add(gas.as_gas()));
}

/// `exact_gas!`: the step's last one wins.
pub fn step_exact_gas(gas: near_sdk::Gas) {
    with_step(|s| s.exact = Some(gas.as_gas()));
}

/// Settings as tag fields: what each asks for, and which are exact.
fn settings_fields(name: &str, settings: &[(u64, bool)]) -> String {
    format!(
        " {name}_settings={} {name}_exact={}",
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
    if !step.meta.profiles() {
        return;
    }
    let mut fields = format!(
        " setting={} exact={} detached={}{}",
        step.exact.unwrap_or(step.reserve),
        u8::from(step.exact.is_some()),
        step.detached,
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
        if calls.iter().any(|p| p.depth() > 0) {
            fields.push_str(&format!(" call_depths={}", joined(calls.iter().map(Pending::depth))));
        }
    }
    if let Some(p) = forward {
        let (ask, exact) = p.setting();
        fields.push_str(&format!(
            " forward=1 forward_prebuilt={} forward_setting={ask} forward_exact={}",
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
    with_ended_step(|s| check_args(&p, s.meta, usize::MAX));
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

/// The current receipt's input length, read into a register only: in the
/// entry, its parameters. `None` natively, where `FlowTester` passes them
/// without an input, so they are charged at their bound.
pub fn input_len() -> Option<u64> {
    #[cfg(target_arch = "wasm32")]
    {
        const REGISTER: u64 = u64::MAX - 8;
        // SAFETY: the register is near-flow's own.
        unsafe {
            near_sys::input(REGISTER);
            Some(near_sys::register_len(REGISTER))
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    None
}

/// `STATE`'s length, read into a register only: not copied into memory.
pub fn read_state_len(key: &[u8]) -> u64 {
    #[cfg(target_arch = "wasm32")]
    {
        const REGISTER: u64 = u64::MAX - 7;
        // SAFETY: the key is a live slice; the register is near-flow's own.
        unsafe {
            if near_sys::storage_read(key.len() as u64, key.as_ptr() as u64, REGISTER) == 1 {
                near_sys::register_len(REGISTER)
            } else {
                0
            }
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    env::storage_read(key).map_or(0, |v| v.len() as u64)
}

/// Fails the transaction if it can't fund `budget`, the flow's most
/// expensive path with every size at its bound (but those the entry knows)
/// and the contract's state at its length now. Before step 0 runs, the
/// arguments of the calls the entry's receipt schedules are left out, and
/// `with_args` is the budget with them at their bounds, for the message.
pub fn check_budget(meta: &FlowMeta, budget: u64, with_args: u64, full: impl FnOnce() -> u64) {
    let prepaid = env::prepaid_gas();
    if budget > config::fees::MAX_PREPAID_GAS {
        env::panic_str(&format!(
            "near-flow: flow `{}` needs {}, more than the {} prepaid gas limit: move large state into \
             near-sdk's lazy collections, or lower its size caps",
            meta.name,
            tgas(budget),
            tgas(config::fees::MAX_PREPAID_GAS)
        ));
    }
    if prepaid.as_gas() < budget {
        let up_to = if with_args > budget {
            format!(
                ", up to {} ({with_args} gas) with the arguments of the calls it makes first",
                tgas(with_args)
            )
        } else {
            String::new()
        };
        let full = full();
        let depths = if full > with_args.max(budget) {
            format!(", and {} ({full} gas) for the depths its calls reserve", tgas(full))
        } else {
            String::new()
        };
        env::panic_str(&format!(
            "near-flow: flow `{}` needs at least {} of prepaid gas ({} gas){up_to}{depths}, got {}",
            meta.name,
            tgas(budget),
            budget,
            tgas(prepaid.as_gas())
        ));
    }
}

/// Whether near-flow was built with its `trace` feature. Checked here, not
/// with `#[cfg]` in generated code, which would test the user crate's
/// features. When false, the tracing code and its strings compile away.
pub const TRACE: bool = cfg!(feature = "trace");

/// Logs a trace line, cut to [`MAX_LINE`] so it can never be the line that
/// crosses a receipt's log limits.
fn log_trace(mut line: String) {
    if line.len() > MAX_LINE {
        cut(&mut line, MAX_LINE - 3);
        line.push_str("...");
    }
    env::log_str(&line);
}

/// `s` cut to at most `len` bytes, at a character boundary.
fn cut(s: &mut String, len: usize) {
    s.truncate(s.floor_char_boundary(len));
}

/// Keeps the first `count` of `items`, each cut to `len` bytes; how many were
/// dropped.
fn cap_strings(items: &mut Vec<String>, count: u8, len: usize) -> usize {
    let dropped = items.len().saturating_sub(count as usize);
    items.truncate(count as usize);
    items.iter_mut().for_each(|s| cut(s, len));
    dropped
}

fn prefix(meta: &FlowMeta, trace: &str) -> String {
    format!("near-flow: {} {}: ", meta.name, trace)
}

/// The entry receipt's trace line. Returns the new flow's trace id (empty
/// without the `trace` feature): the entry receipt's random seed, in full,
/// in hex, so an explorer search for it finds every receipt of the flow.
pub fn trace_start(meta: &FlowMeta) -> String {
    if PROFILE {
        log_step_tag(meta, "entry", 0);
    }
    if !TRACE {
        return String::new();
    }
    // Hex, not Base58: encoding takes the same gas for every seed, so
    // profiling measures the same gas every time.
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let id: String = env::random_seed()
        .iter()
        .flat_map(|b| [HEX[usize::from(b >> 4)], HEX[usize::from(b & 15)]])
        .map(char::from)
        .collect();
    log_trace(format!("{}started at {}, {}", prefix(meta, &id), meta.entry, traced_prepaid()));
    id
}

/// A continuation's notes, and how many were dropped, joined with `; `.
fn notes_text(cont: &Continuation) -> String {
    let mut notes = cont.notes.join("; ");
    if cont.dropped_notes > 0 {
        if !notes.is_empty() {
            notes.push_str("; ");
        }
        notes.push_str(&format!("{} more notes dropped", cont.dropped_notes));
    }
    notes
}

/// A resume receipt's trace line, written before the step's code runs.
pub fn trace_resume(meta: &FlowMeta, cont: &Continuation, results: &[RawResult]) {
    if PROFILE {
        log_step_tag(meta, "resume", cont.step);
    }
    if !TRACE {
        if !cont.notes.is_empty() || cont.dropped_notes > 0 {
            log_trace(format!("{}{}", flow_prefix(meta, "", cont.flow), notes_text(cont)));
        }
        return;
    }
    let at = meta.steps.get(cont.step as usize).copied().unwrap_or("");
    // Only the first calls are labelled; the rest are counted.
    let shown = cont.labels.len().min(results.len());
    let mut calls: Vec<String> = results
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
    let mut notes = notes_text(cont);
    if !notes.is_empty() {
        notes.push_str("; ");
    }
    log_trace(format!(
        "{}step {} at {}, {notes}{}, {}",
        prefix(meta, &cont.trace),
        cont.step,
        at,
        calls.join("; "),
        traced_prepaid()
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

/// Schedules `__flow_note` for notes still pending as the flow ends.
fn send_notes(meta: &FlowMeta, flow: u64) {
    let notes = take_notes();
    if !notes.is_empty() {
        // The step has ended, so its trace id is the ended step's.
        let text = notes.join("; ");
        let trace = with_ended_step(|s| s.trace.clone()).unwrap_or_default();
        let line = format!("{}{text}", flow_prefix(meta, &trace, flow));
        own_call("__flow_note", line_bytes(line), near_sdk::Gas::from_gas(meta.contract.note_gas.get()), 0)
            .detach();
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
///
/// A profiling build reports every receipt, with [`PLANNED_TGAS`] and
/// `????` for the numbers: whether a receipt reports, and the numbers, depend
/// on the plan, so the gas measured would too. This way the measured note is
/// at least as long as any deployment's, and the same whatever the plan.
fn usage_report(meta: &FlowMeta, what: impl FnOnce() -> String, used: u64, room: u64) -> Option<String> {
    let (percent, room) = if PROFILE {
        ("????".to_owned(), PLANNED_TGAS.to_owned())
    } else {
        let percent = over_threshold(used, room, meta.contract.report_gas_above_percent)?;
        let percent = if percent > 999 { ">999".to_owned() } else { percent.to_string() };
        (percent, tgas(room))
    };
    Some(format!("{} used {percent}% of the {room} reserved for its own code", what()))
}

/// What a profiling build traces for gas that depends on the plan (a
/// receipt's prepaid gas, its reservation): as long as the [`tgas`] of the
/// most gas a receipt can have, so that the measured trace is at least as
/// long as any deployment's, and the same whatever the plan.
const PLANNED_TGAS: &str = "????.? Tgas";

/// A receipt's prepaid gas as its trace line shows it.
fn traced_prepaid() -> String {
    if PROFILE {
        PLANNED_TGAS.to_owned()
    } else {
        tgas(env::prepaid_gas().as_gas())
    }
}

/// Reports a resume receipt whose own code came close to the room its
/// reservation left it: `reserve`, less `children`, the static gas and fees
/// of the receipts it is yet to create, and less what the calls it detached
/// cost, which is measured. `children` counts a promise near-sdk's builder
/// built with no static gas and no arguments, so the room can come a little
/// high: the report errs toward silence. The code's share is the profiled
/// bound, so this says how close the code came to it. `own_rest` bounds the
/// receipt's own work after this point (returning). The state it read is
/// already written back. Until ADR 0002 A's regions measure it, the Wasm
/// after this point (encoding the continuation, building the promises)
/// isn't counted, so a
/// report can come a little low. Not in tests, which have no real gas.
fn report_usage(meta: &FlowMeta, r: Reporting, children: u64, own_rest: u64) {
    if tester_active() {
        return;
    }
    let detached = with_ended_step(|s| s.detached_gas).unwrap_or(0);
    let used = env::used_gas().as_gas().saturating_sub(detached).saturating_add(own_rest);
    // An unprofiled resume receipt has its share of unused gas on top of its
    // reservation: what it was given is what it can run out of.
    let reserve = if meta.unprofiled { env::prepaid_gas().as_gas() } else { r.reserve };
    let room = reserve.saturating_sub(children).saturating_sub(detached);
    if let Some(line) = usage_report(meta, || format!("step {}", r.step), used, room) {
        note(line);
    }
}

/// What creating one call of `method` on this contract with `args` bytes of
/// arguments, and `deps` data dependencies, still costs the receipt
/// creating it.
fn receipt_fees(method: &str, args: u64, deps: u64) -> u64 {
    config::fees::receipt(true, method.len() as u64 + args) + config::fees::DEPENDENCY * deps
}

/// At most [`MAX_LINE`] bytes of `s`, at a character boundary: the
/// longest note line or error a flow sends, which the budget charges.
fn line_bytes(mut s: String) -> Vec<u8> {
    cut(&mut s, MAX_LINE);
    s.into_bytes()
}

/// What a call not yet created still costs the receipt creating it, built
/// with at least `planned` static gas: that gas and the receipt's fees.
fn call_cost(p: &Pending, planned: near_sdk::Gas) -> u64 {
    let bytes = config::fees::METHOD_BYTES + p.args_len().unwrap_or(0) as u64;
    p.static_gas(planned).as_gas() + config::fees::receipt(false, bytes)
}

/// What returning `len` bytes still costs a receipt.
fn return_cost(len: usize) -> u64 {
    config::fees::RETURN + config::fees::DATA_RECEIPT_BYTE * len as u64
}

/// Body of the contract-wide `__flow_note`: logs its argument, the receipt's
/// only line.
pub fn note_now() {
    if PROFILE {
        env::log_str("near-flow-profile: - - note 0");
    }
    let line = env::input().unwrap_or_default();
    log_trace(String::from_utf8_lossy(&line).into_owned());
}

/// A loop (`what`, with its location) reached its bound `n`: the trace says
/// so, since the iterations past it don't run.
pub fn trace_bound(meta: &FlowMeta, bound: usize, n: u64) {
    trace_note(|| {
        let what = meta.bounds.get(bound).copied().unwrap_or("a bound");
        format!("{what} reached its bound ({n})")
    });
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

/// The static gas the `i`th call awaited into `next` is built with: its
/// planned gas, and returning its result at its cap. The tester builds calls
/// with this too.
fn planned_call_gas(bound: u64, next: &Continuation, i: usize) -> near_sdk::Gas {
    let result = u64::from(next.caps.get(i).copied().unwrap_or(0)) * config::prices::RESULT_SEND_BYTE;
    near_sdk::Gas::from_gas(bound.saturating_add(result))
}

/// `calls` (joined), then resume with `next`, then a finalizer for it.
/// Returns the finalizer, which the caller returns with `promise_return`.
fn schedule_step(
    meta: &FlowMeta,
    mut calls: Vec<Pending>,
    mut next: Continuation,
    passing: Passing,
    reporting: Option<Reporting>,
) -> Promise {
    // The entry receipt isn't reported: its gas is the caller's.
    let outermost = reporting.is_none();
    if PROFILE {
        with_ended_step(|s| log_schedule(s, Some(next.step), &calls, None));
    }
    let gas = meta.gas.get(next.step as usize).unwrap_or_else(|| env::panic_str("near-flow: unknown step"));
    // A receipt on the way to a call that reserves a depth passes the gas
    // it doesn't hold back down, by weight: to those calls, in proportion
    // to their reservations, and to its resume receipt, for those after
    // it. Nothing else shares it (ADR 0010).
    let weights: Vec<u64> =
        calls.iter().enumerate().map(|(i, p)| meta.depth_weight(&next, i, p, passing.minimum)).collect();
    let passes = !meta.unprofiled && (passing.ahead > 0 || weights.iter().any(|&w| w > 0));
    if passes {
        calls.iter_mut().zip(&weights).filter(|(_, &w)| w == 0).for_each(|(p, _)| p.passing_by());
    }
    // A call that reserves a depth has no static gas: its plan is the
    // weight.
    let planned: Vec<Option<near_sdk::Gas>> = (0..calls.len())
        .map(|i| match weights[i] {
            0 => meta.planned_call(&next, i),
            _ => Some(near_sdk::Gas::from_gas(0)),
        })
        .collect();
    let finalize_args = FinalizeArgs {
        flow: next.flow,
        step: next.step,
        outermost,
        trace: borsh_bounded::BoundedString::truncating(&next.trace),
    };
    let finalize_args = borsh::to_vec(&finalize_args).unwrap();
    // Each finalizer passes the flow's outcome on; the outermost may create
    // `__flow_reject`.
    let finalize_gas = gas.finalize.get()
        + (meta.outcome)().recv
        + if outermost { meta.contract.reject_cost.get() } else { 0 };
    let encode = |next: &Continuation| {
        borsh::to_vec(next).unwrap_or_else(|_| env::panic_str("near-flow: continuation"))
    };
    let mut resume_args = encode(&next);
    if let Some(r) = reporting {
        // A `Promise` creates its receipt when dropped, after this report:
        // the calls, the resume and finalizer receipts, their static gas,
        // and returning the finalizer are all still to come.
        let calls_gas: u64 =
            calls.iter().enumerate().map(|(i, p)| call_cost(p, planned[i].unwrap_or_default())).sum();
        let resume_len = (resume_args.len() as u64) + MAX_REPORT_NOTE;
        let deps = next.caps.len().max(1) as u64;
        let children = calls_gas
            + receipt_fees(meta.resume_method, resume_len, deps)
            + receipt_fees(meta.finalize_method, finalize_args.len() as u64, 1)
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
    let mut calls = calls.into_iter().enumerate().map(|(i, p)| match weights[i] {
        0 => p.build_in(planned[i]),
        w => p.build_passing(w),
    });
    // An empty `join_all` resumes at once.
    let joined = calls.next().map(|first| calls.fold(first, Promise::and));
    let resume_weight = if passes { passing.ahead } else { meta.resume_weight() };
    let resume =
        own_call(meta.resume_method, resume_args, near_sdk::Gas::from_gas(next.reserve), resume_weight);
    let finalize = own_call(meta.finalize_method, finalize_args, near_sdk::Gas::from_gas(finalize_gas), 0);
    match joined {
        Some(joined) => joined.then(resume).then(finalize),
        None => resume.then(finalize),
    }
}

/// Fails the flow when `p`'s arguments are over what its budget charged:
/// `charged`, under the call's own limit.
fn check_args(p: &Pending, meta: &FlowMeta, charged: usize) {
    let limit = p.args_limit(meta.contract.max_args_len).min(charged);
    if let Some(len) = p.args_len().filter(|&len| len > limit) {
        env::panic_str(&format!(
            "near-flow: flow `{}`: the call to {} has {len} bytes of arguments, over the {limit} its budget charged",
            meta.name,
            p.label()
        ));
    }
}

/// A receipt that fails with `message`, so the flow's caller sees a failure
/// after the flow's own state has committed.
fn reject(meta: &FlowMeta, message: Vec<u8>) -> Promise {
    let message =
        String::from_utf8(message).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
    own_call("__flow_reject", line_bytes(message), near_sdk::Gas::from_gas(meta.contract.reject_gas.get()), 0)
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
        Outcome::Await { calls, next, passing } => {
            PromiseOrValue::Promise(schedule_step(handle.meta, calls, next, passing, None))
        }
        // No finalizer above step 0: the caller receives the callee's result
        // directly.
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
            let cap = caps.get(i as usize).map(|&c| c as usize).unwrap_or(0);
            match env::promise_result_checked(i, cap) {
                Ok(bytes) => RawResult::Successful(bytes),
                Err(PromiseError::TooLong(len)) => RawResult::TooLong(len),
                Err(_) => RawResult::Failed,
            }
        })
        .collect()
}

/// Checks that a continuation was created by this code, carrying values of
/// the types this code expects (`layout`), before resuming step `step`. A
/// mismatch panics, so the finalizer sees a failed step.
pub fn check_layout(meta: &FlowMeta, step: u16, layout: u64, schema: &[u8; 8]) {
    if meta.schema(step, layout) != *schema {
        env::panic_str(&format!(
            "near-flow: flow `{}` cannot resume step {step}: it was started by other code, or carries values of \
             other types (contract upgraded without draining?)",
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

/// Refuses to start a flow while the contract drains flows.
pub fn check_drain(meta: &FlowMeta) {
    if crate::drain::is_draining() {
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

/// The end of a resume receipt: schedule the next call (returning its
/// finalizer), or report how the flow ended.
pub fn finish_resume(meta: &FlowMeta, result: StepResult, r: Reporting) {
    let charged = (meta.outcome)();
    let outcome = match result {
        StepResult::Await { calls, next, passing } => {
            return schedule_step(meta, calls, next, passing, Some(r)).as_return().detach();
        }
        StepResult::Forward(p, exit) => {
            let trace_prefix = if TRACE { with_ended_step(|s| prefix(meta, &s.trace)) } else { None };
            let trace_prefix =
                borsh_bounded::BoundedString::truncating_owned(trace_prefix.unwrap_or_default());
            // The forwarded result is the outcome's value.
            let value_len = charged.len.saturating_sub(bound::OUTCOME_HEADER as u64);
            let max_len = u32::try_from(value_len).unwrap_or(u32::MAX);
            let args = borsh::to_vec(&WrapArgs { exit, max_len, trace_prefix }).unwrap();
            let wrap_gas = meta.contract.wrap_gas.get() + charged.recv;
            // Built, but created only when dropped: still to come.
            let forward_gas = call_cost(&p, planned_forward().unwrap_or_default());
            let forward = build_forward(p);
            let children =
                forward_gas + meta.contract.wrap_cost.get() + charged.recv + meta.contract.note_cost.get();
            report_usage(meta, r, children, config::fees::RETURN);
            send_notes(meta, r.flow);
            return forward
                .then(own_call("__flow_wrap", args, near_sdk::Gas::from_gas(wrap_gas), 0))
                .as_return()
                .detach();
        }
        StepResult::Done(value, exit) => FlowOutcome::Done { value, exit },
        StepResult::Fail(msg, exit) => FlowOutcome::Failed { error: line_bytes(msg), exit },
    };
    log_ended_step();
    let bytes = borsh::to_vec(&outcome).unwrap();
    if bytes.len() as u64 > charged.len {
        env::panic_str(&format!(
            "near-flow: flow `{}`'s result is {} bytes, over the {} its budget charged (its type's \
             bound, else `#[flow(max_result_len = ..)]`)",
            meta.name,
            bytes.len(),
            charged.len
        ));
    }
    report_usage(meta, r, meta.contract.note_cost.get(), return_cost(bytes.len()));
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
            // lives in flow code, so there is nothing to undo here: end the
            // flow and report the failure.
            crate::drain::end_flow(args.flow);
            if TRACE && !args.outermost {
                log_trace(format!("{}step {} panicked", prefix(meta, &args.trace), args.step));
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
                format!("{p}failed: {}", error.trim_start_matches("near-flow: "))
            }
            FlowOutcome::Failed { exit, .. } => format!("{p}failed: {}", meta.exit(*exit)),
        };
        log_trace(line);
    }
    match outcome {
        FlowOutcome::Done { value, .. } => env::value_return(&value),
        FlowOutcome::Failed { error, .. } => reject(meta, error).as_return().detach(),
    }
}

/// Logs a finalizer that used more than `report_gas_above_percent` percent of its
/// gas. All its code is near-flow's, so it logs directly.
/// `len`: the encoded outcome's length.
fn report_finalizer(meta: &FlowMeta, args: &FinalizeArgs, len: usize) {
    let used = env::used_gas().as_gas() + return_cost(len);
    // The outermost finalizer's reservation also holds `__flow_reject`'s.
    let room = env::prepaid_gas().as_gas().saturating_sub(if args.outermost {
        meta.contract.reject_cost.get()
    } else {
        0
    });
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
    let (exit, max_len, trace_prefix) =
        args.map(|a| (a.exit, a.max_len, a.trace_prefix.into_inner())).unwrap_or((0, 0, String::new()));
    let outcome = match env::promise_result_checked(0, max_len as usize) {
        Ok(value) => FlowOutcome::Done { value, exit },
        Err(PromiseError::TooLong(len)) => FlowOutcome::Failed {
            error: format!("near-flow: the forwarded call's result is {len} bytes, over the {max_len} its flow's budget charged").into_bytes(),
            exit,
        },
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
    if PROFILE {
        env::log_str("near-flow-profile: - - reject 0");
    }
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
    // The plan is per call written in the step, the floor per call made, in
    // the order profiling saw them; the two differ when branches or loops
    // detach. So any detached call may ask for up to the step's largest plan.
    let planned = CURRENT_STEP.with(|s| {
        let mut s = s.borrow_mut();
        let s = s.as_mut()?;
        check_args(&p, s.meta, usize::MAX);
        let index = s.detached;
        s.detached += 1;
        if PROFILE {
            s.detached_settings.push(p.setting());
        }
        let plans = s.meta.gas.get(s.step as usize).map_or(&[][..], |g| g.detached);
        let floor = plans.get(index).copied().flatten().unwrap_or(0);
        let cap = s.meta.enforced(plans.iter().copied().flatten().max())?;
        Some((near_sdk::Gas::from_gas(floor), near_sdk::Gas::from_gas(cap)))
    });
    let p = match planned {
        Some((floor, cap)) => p.build_within(floor, cap),
        // Never profiled, or an unprofiled flow: the call's own settings apply.
        None => p.build_in(None),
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
