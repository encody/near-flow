use std::marker::PhantomData;

use borsh::{BorshDeserialize, BorshSchema, BorshSerialize};
use near_sdk::{Gas, NearToken, Promise, PromiseError, PromiseOrValue};

use crate::RawResult;

/// The callee's receipt reverted: none of its changes happened, so
/// undoing your own effects is always correct. `?` on an awaited call propagates only
/// this.
#[near_sdk::near(serializers = [json])]
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    BorshSerialize,
    BorshDeserialize,
    BorshSchema,
    borsh_bounded::MaxBorshSize,
)]
pub struct Reverted;

impl std::fmt::Display for Reverted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the called receipt reverted")
    }
}

impl std::error::Error for Reverted {}

/// The callee **committed**, but its return value cannot be read. Treating
/// this as a revert would undo an effect that already happened, so
/// near-flow ships no `From<Unreadable>` impls: handling it is an explicit
/// choice.
#[non_exhaustive]
#[near_sdk::near(serializers = [json])]
#[derive(
    Clone, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize, BorshSchema, borsh_bounded::MaxBorshSize,
)]
pub enum Unreadable {
    /// The bytes did not decode as the expected type. Only their length is
    /// kept: the result itself is in the callee's execution outcome.
    Undecodable {
        /// The result's length in bytes.
        len: usize,
    },
    /// The result exceeded its length cap (16 KiB by default); the payload length is
    /// given.
    TooLong(usize),
}

impl std::fmt::Display for Unreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unreadable::Undecodable { len } => {
                write!(f, "the call committed but its {len}-byte result could not be decoded")
            }
            Unreadable::TooLong(len) => {
                write!(f, "the call committed but its result was too long ({len} bytes)")
            }
        }
    }
}

impl std::error::Error for Unreadable {}

/// What an awaited `Call<T>` resolves to, for every `T` including `()`. The
/// outer `Err` means the callee reverted; the inner `Err` means it committed
/// but its result is unreadable. Decide compensation on the outer layer only.
pub type CallResult<T> = Result<Result<T, Unreadable>, Reverted>;

/// Interop with near-sdk callback code.
impl From<Reverted> for PromiseError {
    fn from(_: Reverted) -> Self {
        PromiseError::Failed
    }
}

/// `TooLong` maps to near-sdk's `PromiseError::TooLong`; an undecodable
/// result has no `PromiseError` counterpart (near-sdk does not decode).
impl TryFrom<Unreadable> for PromiseError {
    type Error = Unreadable;
    fn try_from(u: Unreadable) -> Result<Self, Unreadable> {
        match u {
            Unreadable::TooLong(len) => Ok(PromiseError::TooLong(len)),
            other => Err(other),
        }
    }
}

/// Marker: results are JSON (near-sdk's default).
#[derive(Clone, Copy, Debug, Default)]
pub struct Json;
/// Marker: results are Borsh (`#[result_serializer(borsh)]` on the callee).
#[derive(Clone, Copy, Debug, Default)]
pub struct Borsh;
/// Marker: results are not decoded (`.raw()` / `.returns_raw()`).
#[derive(Clone, Copy, Debug, Default)]
pub struct Raw;

/// Decoding of a call result with format `F`.
pub trait DecodeWith<F>: Sized {
    /// Decodes a call's result, or gives back the bytes that didn't decode.
    fn decode_result(bytes: Vec<u8>) -> Result<Self, Vec<u8>>;
}

/// JSON. `()` decodes from an empty result (what near-sdk produces for a
/// method returning nothing) or `null`; anything else is undecodable.
impl<R: serde::de::DeserializeOwned> DecodeWith<Json> for R {
    fn decode_result(bytes: Vec<u8>) -> Result<Self, Vec<u8>> {
        let decoded =
            if bytes.is_empty() { serde_json::from_slice(b"null") } else { serde_json::from_slice(&bytes) };
        decoded.map_err(|_| bytes)
    }
}

impl<R: BorshDeserialize> DecodeWith<Borsh> for R {
    fn decode_result(bytes: Vec<u8>) -> Result<Self, Vec<u8>> {
        R::try_from_slice(&bytes).map_err(|_| bytes)
    }
}

impl DecodeWith<Raw> for Vec<u8> {
    fn decode_result(bytes: Vec<u8>) -> Result<Self, Vec<u8>> {
        Ok(bytes)
    }
}

/// The settings of a call started with `ext_awaitable`: deposit and
/// unused-gas weight, applied as near-sdk's builder applies them when the
/// call is built, and its `reserve_gas` floors (summed) and last `exact_gas`.
#[derive(Clone, Copy, Debug)]
struct CallConfig {
    deposit: NearToken,
    gas_weight: u64,
    reserve: Gas,
    exact: Option<Gas>,
}

impl Default for CallConfig {
    fn default() -> Self {
        // near-sdk's defaults for ext builders.
        CallConfig {
            deposit: NearToken::from_yoctonear(0),
            gas_weight: 1,
            reserve: Gas::from_gas(0),
            exact: None,
        }
    }
}

type Markers<R, F, S> = PhantomData<fn() -> (R, F, S)>;

enum Source {
    /// A call `#[near_flow::ext]` started, with its arguments encoded; built
    /// as near-sdk's builder builds it once its gas is known.
    Lazy {
        callee: near_sdk::AccountId,
        method: &'static str,
        args: Vec<u8>,
        config: CallConfig,
    },
    Built(Promise),
}

impl Source {
    /// The static gas a call configured after the method asks for given
    /// `min`: at least `min` or its floors if larger, or exactly its
    /// `exact_gas`. 0 for a promise near-sdk's builder built, which keeps the
    /// gas set there.
    fn static_gas(&self, min: Gas) -> Gas {
        self.config().map_or(Gas::from_gas(0), |c| c.exact.unwrap_or(min.max(c.reserve)))
    }

    /// The settings of a call configured after the method.
    fn config(&self) -> Option<&CallConfig> {
        match self {
            Source::Lazy { config, .. } => Some(config),
            Source::Built(_) => None,
        }
    }

    /// Built with its static gas given `min`.
    fn build(self, min: Gas) -> Promise {
        let gas = self.static_gas(min);
        match self {
            Source::Lazy { callee, method, args, config } => Promise::new(callee).function_call_weight(
                method.to_owned(),
                args,
                config.deposit,
                gas,
                near_sdk::GasWeight(config.gas_weight),
            ),
            Source::Built(p) => p,
        }
    }
}

/// Marker: a call started with `ext_awaitable`, whose deposit and gas are set
/// after the method.
#[derive(Clone, Copy, Debug, Default)]
pub struct Configurable;
/// Marker: a call wrapping a `Promise` near-sdk has already built
/// (`.returns::<R>()` and friends); deposit and gas were set on near-sdk's
/// builder.
#[derive(Clone, Copy, Debug, Default)]
pub struct Prebuilt;

/// A typed cross-contract call returning `R`, decoded with `F`: a thin
/// wrapper around a (lazily built) `near_sdk::Promise`.
///
/// `.await` it inside a flow to get a [`CallResult<R>`]. Start one with a
/// `#[near_flow::ext(..)]` interface (`ext_ft::ext_awaitable(account)`), or
/// make any `Promise` awaitable with [`PromiseExt::returns`].
/// `From<Call<R>> for Promise` builds it, so it still composes with `.then` /
/// `.and` and method returns.
#[must_use = "a call does nothing unless it is `.await`ed, forwarded, detached or turned into a Promise"]
pub struct Call<R, F = Json, S = Configurable> {
    pending: Pending,
    _marker: Markers<R, F, S>,
}

impl<R, F> Call<R, F, Configurable> {
    /// Used by `#[near_flow::ext]`: a call of `method` with arguments it has
    /// encoded as near-sdk's `#[ext_contract]` would, built as near-sdk's
    /// builder builds it.
    #[doc(hidden)]
    pub fn __ext(
        account_id: near_sdk::AccountId,
        method: &'static str,
        args: Vec<u8>,
        bounds: crate::__private::bound::CallBounds,
    ) -> Self {
        Call::new(Pending {
            source: Source::Lazy { callee: account_id, method, args, config: CallConfig::default() },
            max_result_len: bounds.result_cap,
            args_bound: bounds.args,
            result_bound: bounds.result,
            depth: 0,
        })
    }

    fn config(&mut self) -> &mut CallConfig {
        match &mut self.pending.source {
            Source::Lazy { config, .. } => config,
            Source::Built(_) => unreachable!("configurable calls are lazy"),
        }
    }

    /// Attaches a deposit (near-sdk's `with_attached_deposit`).
    pub fn deposit(mut self, amount: NearToken) -> Self {
        self.config().deposit = amount;
        self
    }

    /// Sets the NEP-264 weight for unused gas (near-sdk's
    /// `with_unused_gas_weight`). A flow passing unused gas down to a call
    /// with [`Call::reserve_depth`] sets it to 0 ([ADR 0010](https://github.com/encody/near-flow/blob/main/docs/adr/0010-calls-that-come-back.md)).
    pub fn gas_weight(mut self, weight: u64) -> Self {
        self.config().gas_weight = weight;
        self
    }

    /// The least gas this call needs, for when profiling can't see its worst
    /// case (a user-supplied callee, a large result). A floor: `cargo
    /// near-flow profile` records the larger of the floors and the gas the
    /// call used. Floors add up, and an [`Call::exact_gas`] wins over them. Any
    /// expression, set anywhere before the call is awaited, forwarded or
    /// detached ([ADR 0007](https://github.com/encody/near-flow/blob/main/docs/adr/0007-gas-settings-are-profiled.md)). In an unprofiled flow, its static gas.
    pub fn reserve_gas(mut self, gas: Gas) -> Self {
        self.config().reserve = self.config().reserve.saturating_add(gas);
        self
    }

    /// Reserves exactly `gas` for this call, whatever it used when profiled
    /// and any floor: for when the profiled bound is wrong. The last
    /// one wins. Recorded by profiling as [`Call::reserve_gas`] is; in an
    /// unprofiled flow, its static gas.
    pub fn exact_gas(mut self, gas: Gas) -> Self {
        self.config().exact = Some(gas);
        self
    }

    /// Reserves gas for this call to come back to this same call site,
    /// nested, up to `N` times: a flow that awaits itself, flows that await
    /// each other, or a callee that calls back. The flow's budget holds
    /// `N + 1` levels of the recursion, so a transaction that attaches it
    /// can go `N` levels deep; its entry demands only a minimum without
    /// them ([ADR 0010](https://github.com/encody/near-flow/blob/main/docs/adr/0010-calls-that-come-back.md)).
    ///
    /// This sizes gas; it doesn't end a recursion. The flow's own base case
    /// does that. Deeper than `N`, a level runs on whatever gas reaches it,
    /// and is refused where that runs out, which its caller sees as a failed
    /// call. Profiling fails if a test goes deeper than `N`, or if no test
    /// makes the call come back.
    ///
    /// The call gets the gas its receipt doesn't hold back, passed down by
    /// weight: in that receipt, and those leading to it, other calls get no
    /// share of unused gas, whatever their [`Call::gas_weight`]. It can't
    /// have an [`Call::exact_gas`]. Only for an awaited call: a
    /// forwarded or detached call with a depth panics.
    pub fn reserve_depth<const N: u32>(mut self) -> Self {
        self.pending.depth = N;
        self
    }
}

impl<R, F, S> Call<R, F, S> {
    fn new(pending: Pending) -> Self {
        Call { pending, _marker: PhantomData }
    }

    fn from_promise(p: Promise) -> Self {
        Call::new(Pending {
            source: Source::Built(p),
            max_result_len: None,
            args_bound: None,
            result_bound: None,
            depth: 0,
        })
    }

    /// Lowers the result length read for this call below the cap its flow's
    /// budget charged (the interface method's `#[max_result_len(..)]`, else
    /// the contract's `#[flow(max_result_len = ..)]`, else 16 KiB, or the
    /// result type's bound if smaller). Longer results are
    /// [`Unreadable::TooLong`]. Raise a cap where the budget sees it: on the
    /// interface method, or in `#[flow]`.
    pub fn max_result_len(mut self, len: usize) -> Self {
        self.pending.max_result_len = Some(len);
        self
    }

    /// What its settings ask for, built outside a flow: its floors or its
    /// exact setting are its static gas.
    fn into_promise(self) -> Promise {
        self.pending.build_with_min_gas(Gas::from_gas(0))
    }

    /// Skips decoding: resolves to the raw bytes. Only
    /// [`Unreadable::TooLong`] can occur.
    pub fn raw(self) -> Call<Vec<u8>, Raw, S> {
        Call::new(Pending { result_bound: None, ..self.pending })
    }

    /// Tail call: `return call.forward()` ends the flow and the caller
    /// receives the callee's result. Only valid in `return` / tail position of a flow: anywhere
    /// else in a flow it is a compile error.
    pub fn forward(self) -> Forwarded<R> {
        no_depth(&self.pending, "forwarded");
        Forwarded { pending: self.pending, _marker: PhantomData }
    }

    /// Fire and forget: scheduled from the current receipt, and nothing
    /// waits for it.
    pub fn detach(self) {
        no_depth(&self.pending, "detached");
        crate::__private::detach(self.pending);
    }
}

/// A depth is reserved only for an awaited call, whose level the flow
/// waits for (ADR 0010).
fn no_depth(p: &Pending, how: &str) {
    if p.depth > 0 {
        near_sdk::env::panic_str(&format!(
            "near-flow: the call to {} reserves a depth, but is {how}: only an awaited call can",
            p.label()
        ));
    }
}

impl<R, F, S> From<Call<R, F, S>> for Promise {
    fn from(call: Call<R, F, S>) -> Promise {
        call.into_promise()
    }
}

impl<R, F, S> From<Call<R, F, S>> for PromiseOrValue<R> {
    fn from(call: Call<R, F, S>) -> PromiseOrValue<R> {
        PromiseOrValue::Promise(call.into_promise())
    }
}

impl<R, F, S> std::fmt::Debug for Call<R, F, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Call").field("max_result_len", &self.pending.max_result_len).finish_non_exhaustive()
    }
}

/// Makes an untyped `near_sdk::Promise` awaitable, at the end of the chain:
/// for interfaces you can't annotate and inline-built promises.
pub trait PromiseExt {
    /// Decodes the result as JSON (near-sdk's default).
    fn returns<R>(self) -> Call<R, Json, Prebuilt>;
    /// Decodes the result as Borsh.
    fn returns_borsh<R>(self) -> Call<R, Borsh, Prebuilt>;
    /// Does not decode: resolves to the raw bytes.
    fn returns_raw(self) -> Call<Vec<u8>, Raw, Prebuilt>;
}

impl PromiseExt for Promise {
    fn returns<R>(self) -> Call<R, Json, Prebuilt> {
        Call::from_promise(self)
    }
    fn returns_borsh<R>(self) -> Call<R, Borsh, Prebuilt> {
        Call::from_promise(self)
    }
    fn returns_raw(self) -> Call<Vec<u8>, Raw, Prebuilt> {
        Call::from_promise(self)
    }
}

/// The result of [`Call::forward`]; see there.
#[must_use = "use `return call.forward()` inside a flow"]
pub struct Forwarded<R> {
    pub(crate) pending: Pending,
    _marker: PhantomData<fn() -> R>,
}

/// One call an awaiting step schedules. Not part of the public API.
#[doc(hidden)]
pub struct Pending {
    source: Source,
    /// The call's own `.max_result_len(..)`, else its interface method's.
    max_result_len: Option<usize>,
    /// The bounds of the arguments' and the result's types, when
    /// `#[near_flow::ext]` started the call and they have one.
    args_bound: Option<usize>,
    result_bound: Option<usize>,
    /// [`Call::reserve_depth`]'s `N`: how many times the call may come back
    /// to its own call site, nested, with gas reserved for it (ADR 0010).
    depth: u32,
}

impl Pending {
    /// [`Call::reserve_depth`]'s `N`; 0 if not set.
    pub(crate) fn depth(&self) -> u32 {
        self.depth
    }

    /// Where a flow passes unused gas down (ADR 0010): a weight of 0. A
    /// call near-sdk's builder built keeps its own.
    pub(crate) fn passing_by(&mut self) {
        if let Source::Lazy { config, .. } = &mut self.source {
            config.gas_weight = 0;
        }
    }

    /// A call that reserves a depth, built with no static gas and the
    /// unused gas `weight` passes down to it (ADR 0010).
    pub(crate) fn build_passing(self, weight: u64) -> Promise {
        let label = self.label();
        match self.source {
            Source::Lazy { callee, method, args, config } => {
                if config.exact.is_some() {
                    near_sdk::env::panic_str(&format!(
                        "near-flow: the call to {label} reserves a depth, so it gets the gas passed down to \
                         it: it can't have `exact_gas`"
                    ));
                }
                Promise::new(callee).function_call_weight(
                    method.to_owned(),
                    args,
                    config.deposit,
                    Gas::from_gas(0),
                    near_sdk::GasWeight(weight),
                )
            }
            Source::Built(p) => p,
        }
    }

    /// `callee method`, for traces.
    pub(crate) fn label(&self) -> String {
        match &self.source {
            Source::Lazy { callee, method, .. } => format!("{callee} {method}"),
            Source::Built(_) => "promise".to_owned(),
        }
    }

    /// The encoded arguments' length, when `#[near_flow::ext]` encoded them.
    pub(crate) fn args_len(&self) -> Option<usize> {
        match &self.source {
            Source::Lazy { args, .. } => Some(args.len()),
            Source::Built(_) => None,
        }
    }

    /// The static gas it is built with given `min` (see [`Source::static_gas`]).
    pub(crate) fn static_gas(&self, min: Gas) -> Gas {
        self.source.static_gas(min)
    }

    /// Built with [`Pending::static_gas`] (unless near-sdk's builder already
    /// built it).
    pub(crate) fn build_with_min_gas(self, min: Gas) -> Promise {
        self.source.build(min)
    }

    /// Built in a flow step with the gas its flow reserved for it,
    /// `planned`, or outside one or in an unprofiled flow (`None`) with no
    /// floor. In a step, a gas setting above `planned` is one profiling
    /// didn't see; attaching it would take gas the rest of the flow is
    /// counting on.
    pub(crate) fn build_in(self, planned: Option<Gas>) -> Promise {
        match planned {
            Some(planned) => self.build_within(planned, planned),
            None => self.build_with_min_gas(Gas::from_gas(0)),
        }
    }

    /// Built in a flow step with at least `floor` static gas. A gas setting
    /// above `cap`, the most the flow reserved for any call it could be, is
    /// one profiling didn't see; attaching it would take gas the rest of the
    /// flow is counting on.
    pub(crate) fn build_within(self, floor: Gas, cap: Gas) -> Promise {
        let asked = self.static_gas(floor);
        if asked > cap {
            near_sdk::env::panic_str(&format!(
                "near-flow: call to {} asks for {} gas but its flow reserved {}: run `cargo near-flow \
                 profile` with a test that makes this call with this setting, or mark the flow \
                 `#[flow(unprofiled)]`",
                self.label(),
                asked.as_gas(),
                cap.as_gas()
            ));
        }
        self.build_with_min_gas(floor)
    }

    /// What the call's own settings ask for, for profiling: its static gas
    /// with no floor, and whether that is exact.
    pub(crate) fn setting(&self) -> (u64, bool) {
        let exact = self.source.config().is_some_and(|c| c.exact.is_some());
        (self.static_gas(Gas::from_gas(0)).as_gas(), exact)
    }

    pub(crate) fn prebuilt(&self) -> bool {
        matches!(self.source, Source::Built(_))
    }

    /// The most argument bytes the budget charges for this call: its
    /// arguments' bound, under the contract's cap. A call near-sdk's builder
    /// built isn't measured.
    pub(crate) fn args_limit(&self, contract_cap: usize) -> usize {
        self.args_bound.map_or(contract_cap, |b| b.min(contract_cap))
    }

    /// The result cap a resume reads it with: `charged`, what the budget
    /// charged for it, lowered by the call's own cap and its type's bound.
    pub(crate) fn result_cap(&self, charged: usize) -> usize {
        [self.max_result_len, self.result_bound].into_iter().flatten().fold(charged, usize::min)
    }
}

/// Something a flow can `.await`: a [`Call`] or a [`Join`] of awaitables.
#[diagnostic::on_unimplemented(
    message = "a flow can only `.await` a `near_flow::Call` or a join of them, not `{Self}`",
    note = "to start another flow, `.await` a call to this contract through an `#[near_flow::ext]` interface: a \
            receipt runs one flow (ADR 0008)"
)]
pub trait Awaitable {
    /// What the flow resumes with.
    type Output;
    /// Appends the calls to schedule, in order.
    #[doc(hidden)]
    fn into_pending(self, out: &mut Vec<Pending>);
    /// Reads this awaitable's results, in the same order.
    #[doc(hidden)]
    fn resume(results: &mut dyn Iterator<Item = RawResult>) -> Self::Output;
    /// How many calls it schedules; 0 when that varies ([`JoinAll`]),
    /// which rules it out inside [`Join`] and [`JoinAll`].
    #[doc(hidden)]
    const CALLS: usize;
    /// The most calls it schedules.
    #[doc(hidden)]
    const MAX_CALLS: usize = Self::CALLS;
}

impl<R: DecodeWith<F>, F, S> Awaitable for Call<R, F, S> {
    type Output = CallResult<R>;
    const CALLS: usize = 1;

    fn into_pending(self, out: &mut Vec<Pending>) {
        out.push(self.pending);
    }

    fn resume(results: &mut dyn Iterator<Item = RawResult>) -> Self::Output {
        match results.next().unwrap_or_else(|| near_sdk::env::panic_str("near-flow: missing promise result"))
        {
            RawResult::Successful(bytes) => {
                Ok(R::decode_result(bytes).map_err(|raw| Unreadable::Undecodable { len: raw.len() }))
            }
            RawResult::TooLong(len) => Ok(Err(Unreadable::TooLong(len))),
            RawResult::Failed => Err(Reverted),
        }
    }
}

/// Several awaitables run in parallel; built by [`join!`](crate::join).
#[must_use = "a join does nothing unless it is `.await`ed"]
pub struct Join<T>(pub T);

macro_rules! impl_join {
    ($($name:ident)+) => {
        impl<$($name: Awaitable),+> Awaitable for Join<($($name,)+)> {
            type Output = ($($name::Output,)+);
            const CALLS: usize = 0 $(+ $name::CALLS)+;

            #[allow(non_snake_case)]
            fn into_pending(self, out: &mut Vec<Pending>) {
                $(const { assert!($name::CALLS > 0, "near-flow: `join_all` can't be nested in `join!`") };)+
                let ($($name,)+) = self.0;
                $($name.into_pending(out);)+
            }

            fn resume(results: &mut dyn Iterator<Item = RawResult>) -> Self::Output {
                ($($name::resume(results),)+)
            }
        }
    };
}

impl_join!(A);
impl_join!(A B);
impl_join!(A B C);
impl_join!(A B C D);
impl_join!(A B C D E);
impl_join!(A B C D E G);
impl_join!(A B C D E G H);
impl_join!(A B C D E G H I);

/// Up to `N` awaitables of one type run in parallel; built by [`join_all`].
#[must_use = "a join does nothing unless it is `.await`ed"]
pub struct JoinAll<A, const N: usize> {
    calls: crate::BoundedVec<A, N>,
}

/// Awaits all of `calls` in parallel, resuming with a
/// [`BoundedVec`](crate::BoundedVec) of their results, in order, after one
/// receipt boundary. All of them run together; there are at most `N`, so
/// the budget covers them all.
///
/// Build the list with its bound: map one you have with
/// [`BoundedVec::map`](crate::BoundedVec::map), convert any other with
/// `try_into()` and handle a list that is too long, or take its first `N` on
/// purpose with [`BoundedVec::truncating`](crate::BoundedVec::truncating).
///
/// `N` times the receipts per call is at most 128, the most a callback can
/// wait for. Write the call in the `.await` itself, with `N` in its
/// turbofish (`join_all::<5, _>(..)`): the macro plans the budget before the
/// compiler infers types, so it reads `N` from there.
///
/// ```
/// # use near_flow::prelude::*;
/// # use near_sdk::{json_types::U128, near, AccountId, PanicOnDefault};
/// # #[near_flow::ext(ext_ft)]
/// # pub trait FungibleToken {
/// #     fn ft_balance_of(&self, account_id: AccountId) -> U128;
/// # }
/// # #[near(contract_state)]
/// # #[derive(PanicOnDefault)]
/// # pub struct C {}
/// # #[near_flow::flow(unprofiled)]
/// # #[near]
/// # impl C {
/// # pub async fn read(&mut self, ft: AccountId, accounts: BoundedVec<AccountId, 5>) {
/// let reads = join_all::<5, _>(
///     accounts.map(|a| ext_ft::ext_awaitable(ft.clone()).ft_balance_of(a)),
/// )
/// .await;
/// # let _ = reads;
/// # }
/// # }
/// # fn main() {}
/// ```
pub fn join_all<const N: usize, A: Awaitable>(calls: crate::BoundedVec<A, N>) -> JoinAll<A, N> {
    const { assert!(N * A::CALLS <= 128, "near-flow: `join_all` can wait for at most 128 receipts") };
    JoinAll { calls }
}

impl<A: Awaitable, const N: usize> Awaitable for JoinAll<A, N> {
    type Output = borsh_bounded::BoundedVec<A::Output, N>;
    const CALLS: usize = 0;
    const MAX_CALLS: usize = N * A::CALLS;

    fn into_pending(self, out: &mut Vec<Pending>) {
        const { assert!(A::CALLS > 0, "near-flow: `join_all` can't be nested in `join_all`") };
        for a in self.calls {
            a.into_pending(out);
        }
    }

    fn resume(results: &mut dyn Iterator<Item = RawResult>) -> Self::Output {
        let results: Vec<RawResult> = results.collect();
        let count = results.len() / A::CALLS;
        let mut results = results.into_iter();
        borsh_bounded::BoundedVec::truncating((0..count).map(|_| A::resume(&mut results)))
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    /// The static gas a call converted into a `Promise` is built with.
    fn built_with(configure: impl FnOnce(Call<u64>) -> Call<u64>) -> u64 {
        let bounds = crate::__private::bound::CallBounds::default();
        let call = Call::<u64>::__ext("svc.near".parse().unwrap(), "get", b"{}".to_vec(), bounds);
        let before = near_sdk::test_utils::get_created_receipts().len();
        drop(Promise::from(configure(call)));
        let receipts = near_sdk::test_utils::get_created_receipts();
        let receipt = receipts[before..].last().expect("a receipt");
        receipt
            .actions
            .iter()
            .find_map(|a| match a {
                near_sdk::mock::MockAction::FunctionCallWeight { prepaid_gas, .. } => {
                    Some(prepaid_gas.as_gas())
                }
                _ => None,
            })
            .expect("a function call")
    }

    #[test]
    fn a_call_outside_a_flow_is_built_with_its_setting() {
        assert_eq!(built_with(|c| c), 0);
        assert_eq!(built_with(|c| c.reserve_gas(Gas::from_tgas(5))), Gas::from_tgas(5).as_gas());
        assert_eq!(built_with(|c| c.exact_gas(Gas::from_tgas(30))), Gas::from_tgas(30).as_gas());
    }

    #[test]
    fn floors_add_up_and_exact_gas_wins() {
        let tgas = |n| Gas::from_tgas(n).as_gas();
        assert_eq!(
            built_with(|c| c.reserve_gas(Gas::from_tgas(5)).reserve_gas(Gas::from_tgas(20))),
            tgas(25)
        );
        let reserved_after = |c: Call<u64>| c.exact_gas(Gas::from_tgas(5)).reserve_gas(Gas::from_tgas(20));
        assert_eq!(built_with(reserved_after), tgas(5), "exact gas wins whatever the order");
        let exact_twice = |c: Call<u64>| c.exact_gas(Gas::from_tgas(5)).exact_gas(Gas::from_tgas(7));
        assert_eq!(built_with(exact_twice), tgas(7), "the last exact setting wins");
    }
}
