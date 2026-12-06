use std::marker::PhantomData;

use borsh::{BorshDeserialize, BorshSchema, BorshSerialize};
use near_sdk::{Gas, NearToken, Promise, PromiseError, PromiseOrValue};

use crate::RawResult;

/// The callee's receipt reverted: none of its changes happened, so
/// undoing your own effects is always correct. `?` on an awaited call propagates only
/// this.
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
    serde::Serialize,
    serde::Deserialize,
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
#[derive(
    Clone,
    Debug,
    PartialEq,
    Eq,
    BorshSerialize,
    BorshDeserialize,
    BorshSchema,
    serde::Serialize,
    serde::Deserialize,
    borsh_bounded::MaxBorshSize,
)]
pub enum Unreadable {
    /// The bytes did not decode as the expected type. Only their length is
    /// kept: the result itself is in the callee's execution outcome.
    Undecodable { len: usize },
    /// The result exceeded the length cap ([`crate::config::MAX_RESULT_LEN`] by default); the payload length is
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

/// Deposit and gas for a call started with `ext_awaitable`, applied with
/// near-sdk's own `with_attached_deposit` / `with_static_gas` /
/// `with_unused_gas_weight` when the call is built.
#[derive(Clone, Copy, Debug)]
pub struct CallConfig {
    pub deposit: NearToken,
    pub static_gas: Gas,
    pub gas_weight: u64,
}

impl Default for CallConfig {
    fn default() -> Self {
        // near-sdk's defaults for ext builders.
        CallConfig { deposit: NearToken::from_yoctonear(0), static_gas: Gas::from_gas(0), gas_weight: 1 }
    }
}

type Build = Box<dyn FnOnce(CallConfig) -> Promise>;
type Markers<R, F, S> = PhantomData<fn() -> (R, F, S)>;

enum Source {
    Lazy { build: Build, config: CallConfig },
    Built(Promise),
}

impl Source {
    /// A call configured after the method gets `gas` static gas; a prebuilt
    /// promise keeps the gas near-sdk's builder gave it.
    fn build_with_gas(self, gas: Gas) -> Promise {
        match self {
            Source::Lazy { build, mut config } => {
                config.static_gas = gas;
                build(config)
            }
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
    source: Source,
    max_result_len: Option<usize>,
    max_args_len: Option<usize>,
    /// The encoded arguments' length, when `#[near_flow::ext]` built them.
    args_len: Option<usize>,
    /// The bounds of the arguments' and the result's types, when
    /// `#[near_flow::ext]` built the call and they have one.
    args_bound: Option<usize>,
    result_bound: Option<usize>,
    label: Option<(near_sdk::AccountId, &'static str)>,
    hint: Option<Gas>,
    exact: Option<Gas>,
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
        let args_len = args.len();
        let callee = account_id.clone();
        let build = move |c: CallConfig| {
            Promise::new(callee).function_call_weight(
                method.to_owned(),
                args,
                c.deposit,
                c.static_gas,
                near_sdk::GasWeight(c.gas_weight),
            )
        };
        Call {
            source: Source::Lazy { build: Box::new(build), config: CallConfig::default() },
            max_result_len: bounds.result_cap,
            max_args_len: None,
            args_len: Some(args_len),
            args_bound: bounds.args,
            result_bound: bounds.result,
            label: Some((account_id, method)),
            hint: None,
            exact: None,
            _marker: PhantomData,
        }
    }

    fn config(&mut self) -> &mut CallConfig {
        match &mut self.source {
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
    /// `with_unused_gas_weight`).
    pub fn gas_weight(mut self, weight: u64) -> Self {
        self.config().gas_weight = weight;
        self
    }
}

impl<R, F, S> Call<R, F, S> {
    fn from_promise(p: Promise) -> Self {
        Call {
            source: Source::Built(p),
            max_result_len: None,
            max_args_len: None,
            args_len: None,
            args_bound: None,
            result_bound: None,
            label: None,
            hint: None,
            exact: None,
            _marker: PhantomData,
        }
    }

    /// Caps the result length read for this call (default: the contract's
    /// `#[flows(max_result_len = ..)]`, else the interface method's
    /// `#[max_result_len(..)]`, else 16 KiB). Longer results are
    /// [`Unreadable::TooLong`].
    pub fn max_result_len(mut self, len: usize) -> Self {
        self.max_result_len = Some(len);
        self
    }

    /// Lowers the cap on this call's encoded arguments below the contract's
    /// `#[flows(max_args_len = ..)]` (64 KiB by default), which the flow's
    /// budget charges unless the arguments' types have a smaller bound. An
    /// awaited call over its cap is never sent: the `.await` resolves every
    /// call in it as [`Reverted`]. A detached or forwarded one panics.
    pub fn max_args_len(mut self, len: usize) -> Self {
        self.max_args_len = Some(len);
        self
    }

    /// The least gas this call needs, for when profiling can't see its worst
    /// case (a user-supplied callee, a large result). A floor: `cargo
    /// near-flow profile` records the larger of the hint and the gas the call
    /// used. Any expression, set anywhere before the call is awaited,
    /// forwarded or detached (ADR 0007). In an unprofiled flow, its static gas.
    pub fn gas_hint(mut self, gas: Gas) -> Self {
        // The last setting wins, as for any builder setting.
        (self.hint, self.exact) = (Some(gas), None);
        self
    }

    /// Reserves exactly `gas` for this call, whatever it used when profiled
    /// and any gas hint: for when the profiled bound is wrong. A call built
    /// with near-sdk's builder (`.returns::<R>()` and friends) keeps its
    /// static gas; the override sets the share of unused gas reserved for it.
    /// Recorded by profiling as [`Call::gas_hint`] is; in an unprofiled flow,
    /// its static gas.
    pub fn gas_override(mut self, gas: Gas) -> Self {
        (self.hint, self.exact) = (None, Some(gas));
        self
    }

    /// What its settings ask for, built outside a flow: a hint or an
    /// override is its static gas.
    fn into_promise(self) -> Promise {
        let gas = self.exact.or(self.hint).unwrap_or(Gas::from_gas(0));
        self.source.build_with_gas(gas)
    }

    /// Skips decoding: resolves to the raw bytes. Only
    /// [`Unreadable::TooLong`] can occur.
    pub fn raw(self) -> Call<Vec<u8>, Raw, S> {
        Call {
            source: self.source,
            max_result_len: self.max_result_len,
            max_args_len: self.max_args_len,
            args_len: self.args_len,
            args_bound: self.args_bound,
            result_bound: None,
            label: self.label,
            hint: self.hint,
            exact: self.exact,
            _marker: PhantomData,
        }
    }

    /// Tail call: `return call.forward()` ends the flow and the caller
    /// receives the callee's result. The flow's locks are released before the
    /// call runs. Only valid in `return` / tail position of a flow.
    pub fn forward(self) -> Forwarded<R> {
        Forwarded { pending: self.into_pending_one(), _marker: PhantomData }
    }

    /// Fire and forget: scheduled from the current receipt, and nothing
    /// waits for it.
    pub fn detach(self) {
        crate::__private::detach(self.into_pending_one());
    }

    fn into_pending_one(self) -> Pending {
        Pending {
            source: self.source,
            max_result_len: self.max_result_len,
            max_args_len: self.max_args_len,
            args_len: self.args_len,
            args_bound: self.args_bound,
            result_bound: self.result_bound,
            label: self.label,
            hint: self.hint,
            exact: self.exact,
        }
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
        f.debug_struct("Call").field("max_result_len", &self.max_result_len).finish_non_exhaustive()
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
    pub(crate) max_result_len: Option<usize>,
    pub(crate) max_args_len: Option<usize>,
    pub(crate) args_len: Option<usize>,
    pub(crate) args_bound: Option<usize>,
    pub(crate) result_bound: Option<usize>,
    label: Option<(near_sdk::AccountId, &'static str)>,
    pub(crate) hint: Option<Gas>,
    exact: Option<Gas>,
}

impl Pending {
    /// `callee method`, for traces.
    pub(crate) fn label(&self) -> String {
        match &self.label {
            Some((account, method)) => format!("{account} {method}"),
            None => "promise".to_owned(),
        }
    }

    /// The static gas asked for given `min`: at least `min` or the call's
    /// gas hint if larger, or exactly its gas override.
    fn asked(&self, min: Gas) -> Gas {
        self.exact.unwrap_or_else(|| min.max(self.hint.unwrap_or(Gas::from_gas(0))))
    }

    /// The static gas it is built with given `min`: [`Pending::build_with_min_gas`]'s,
    /// or 0 for a promise near-sdk's builder built.
    pub(crate) fn static_gas(&self, min: Gas) -> Gas {
        match &self.source {
            Source::Lazy { .. } => self.asked(min),
            Source::Built(_) => Gas::from_gas(0),
        }
    }

    /// Built with [`Pending::static_gas`] (unless near-sdk's builder already
    /// built it).
    pub(crate) fn build_with_min_gas(self, min: Gas) -> Promise {
        let gas = self.asked(min);
        self.source.build_with_gas(gas)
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
    /// with no floor, and whether that is an override.
    pub(crate) fn setting(&self) -> (u64, bool) {
        (self.static_gas(Gas::from_gas(0)).as_gas(), self.exact.is_some())
    }

    pub(crate) fn prebuilt(&self) -> bool {
        matches!(self.source, Source::Built(_))
    }

    /// The most argument bytes the budget can have charged for this call:
    /// its arguments' bound, under the contract's cap, which the call's own
    /// cap can only lower. A call near-sdk's builder built isn't measured.
    pub(crate) fn args_limit(&self, contract_cap: usize) -> usize {
        let own = self.max_args_len.unwrap_or(contract_cap).min(contract_cap);
        self.args_bound.map_or(own, |b| b.min(own))
    }

    /// Its arguments' length, when it is over [`Pending::args_limit`].
    pub(crate) fn args_over(&self, contract_cap: usize) -> Option<(usize, usize)> {
        let limit = self.args_limit(contract_cap);
        self.args_len.filter(|&len| len > limit).map(|len| (len, limit))
    }

    /// The result cap a resume reads it with: its own, else the contract's,
    /// else the default; lowered to the result type's bound.
    pub(crate) fn result_cap(&self, contract_cap: Option<usize>) -> usize {
        let cap = self.max_result_len.or(contract_cap).unwrap_or(crate::config::MAX_RESULT_LEN);
        self.result_bound.map_or(cap, |b| b.min(cap))
    }
}

/// Something a flow can `.await`: a [`Call`] or a [`Join`] of awaitables.
pub trait Awaitable {
    /// What the flow resumes with.
    type Output;
    /// Appends the calls to schedule, in order.
    #[doc(hidden)]
    fn into_pending(self, out: &mut Vec<Pending>);
    /// Reads this awaitable's results, in the same order.
    #[doc(hidden)]
    fn resume(results: &mut dyn Iterator<Item = RawResult>) -> Self::Output;
    /// How many calls it schedules; 0 when that varies ([`JoinAtMost`]),
    /// which rules it out inside [`Join`] and [`JoinAtMost`].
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
        out.push(self.into_pending_one());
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
                $(const { assert!($name::CALLS > 0, "near-flow: `join_at_most` can't be nested in `join!`") };)+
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

/// Up to `N` awaitables of one type run in parallel; built by [`join_at_most`].
#[must_use = "a join does nothing unless it is `.await`ed"]
pub struct JoinAtMost<A, const N: usize> {
    calls: Vec<A>,
}

/// Awaits the first `N` of `calls` in parallel, resuming with a
/// [`BoundedVec`](crate::BoundedVec) of their results, in order, after one
/// receipt boundary. Calls past `N` are never
/// created or sent; check the count first if they matter. `N` caps how many
/// calls are made, not how many run at once: all of them run together.
///
/// `N` times the receipts per call is at most 128, the most a callback can
/// wait for. Write the call in the `.await` itself, so the gas plan sees `N`.
///
/// ```ignore
/// let reads = join_at_most::<5, _>(
///     accounts.iter().map(|a| ext_ft::ext_awaitable(ft.clone()).ft_balance_of(a.clone())),
/// )
/// .await;
/// ```
pub fn join_at_most<const N: usize, A: Awaitable>(calls: impl IntoIterator<Item = A>) -> JoinAtMost<A, N> {
    const { assert!(N * A::CALLS <= 128, "near-flow: `join_at_most` can wait for at most 128 receipts") };
    JoinAtMost { calls: calls.into_iter().take(N).collect() }
}

impl<A, const N: usize> JoinAtMost<A, N> {
    /// How many calls it sends.
    pub fn len(&self) -> usize {
        self.calls.len()
    }

    pub fn is_empty(&self) -> bool {
        self.calls.is_empty()
    }
}

impl<A: Awaitable, const N: usize> Awaitable for JoinAtMost<A, N> {
    type Output = borsh_bounded::BoundedVec<A::Output, N>;
    const CALLS: usize = 0;
    const MAX_CALLS: usize = N * A::CALLS;

    fn into_pending(self, out: &mut Vec<Pending>) {
        const { assert!(A::CALLS > 0, "near-flow: `join_at_most` can't be nested in `join_at_most`") };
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
        assert_eq!(built_with(|c| c.gas_hint(Gas::from_tgas(5))), Gas::from_tgas(5).as_gas());
        assert_eq!(built_with(|c| c.gas_override(Gas::from_tgas(30))), Gas::from_tgas(30).as_gas());
    }

    #[test]
    fn the_last_gas_setting_wins() {
        let hinted = |c: Call<u64>| c.gas_override(Gas::from_tgas(5)).gas_hint(Gas::from_tgas(20));
        assert_eq!(built_with(hinted), Gas::from_tgas(20).as_gas());
        let overridden = |c: Call<u64>| c.gas_hint(Gas::from_tgas(20)).gas_override(Gas::from_tgas(5));
        assert_eq!(built_with(overridden), Gas::from_tgas(5).as_gas());
    }
}
