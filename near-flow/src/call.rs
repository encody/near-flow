use std::marker::PhantomData;

use borsh::{BorshDeserialize, BorshSchema, BorshSerialize};
use near_sdk::{AccountId, Gas, GasWeight, NearToken, Promise};

use crate::config;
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
)]
pub enum Unreadable {
    /// The bytes did not decode as the expected type.
    Undecodable { raw: Vec<u8> },
    /// The result exceeded [`config::MAX_RESULT_LEN`]; the payload length is
    /// given.
    TooLong(usize),
}

impl std::fmt::Display for Unreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unreadable::Undecodable { raw } => {
                write!(f, "the call committed but its {}-byte result could not be decoded", raw.len())
            }
            Unreadable::TooLong(len) => {
                write!(f, "the call committed but its result was too long ({len} bytes)")
            }
        }
    }
}

impl std::error::Error for Unreadable {}

/// What an awaited `Call<T>` resolves to. The outer `Err` means the callee
/// reverted; the inner `Err` means it committed but its result is
/// unreadable. A `Call<()>` resolves to `Result<(), Reverted>` instead.
pub type CallResult<T> = Result<Result<T, Unreadable>, Reverted>;

/// Marker: arguments and results are JSON (near-sdk's default).
#[derive(Clone, Copy, Debug, Default)]
pub struct Json;
/// Marker: arguments and results are Borsh (`#[serializer(borsh)]` /
/// `#[result_serializer(borsh)]` on the callee).
#[derive(Clone, Copy, Debug, Default)]
pub struct Borsh;

/// Decoding of a call result with serializer `F`.
pub trait DecodeWith<F>: Sized {
    fn decode_result(bytes: &[u8]) -> Option<Self>;
}

impl<R: serde::de::DeserializeOwned> DecodeWith<Json> for R {
    fn decode_result(bytes: &[u8]) -> Option<Self> {
        match serde_json::from_slice(bytes) {
            Ok(v) => Some(v),
            // Methods that return nothing (such as `ft_transfer`) produce an
            // empty result. Accept it for `()` (and anything else that reads
            // `null`).
            Err(_) if bytes.is_empty() => serde_json::from_slice(b"null").ok(),
            Err(_) => None,
        }
    }
}

impl<R: BorshDeserialize> DecodeWith<Borsh> for R {
    fn decode_result(bytes: &[u8]) -> Option<Self> {
        R::try_from_slice(bytes).ok()
    }
}

/// Everything needed to schedule one function call.
#[derive(Clone, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct CallDescriptor {
    pub receiver_id: AccountId,
    pub method: String,
    pub args: Vec<u8>,
    /// Attached deposit in yoctoNEAR.
    pub deposit: u128,
    /// Static gas in gas units.
    pub static_gas: u64,
    /// NEP-264 weight for unused gas.
    pub gas_weight: u64,
}

// `AccountId` only implements `BorshSchema` with near-sdk's `abi` feature;
// its Borsh layout is a `String`.
impl BorshSchema for CallDescriptor {
    fn add_definitions_recursively(
        definitions: &mut std::collections::BTreeMap<borsh::schema::Declaration, borsh::schema::Definition>,
    ) {
        use borsh::schema::{Definition, Fields};
        let fields = Fields::NamedFields(vec![
            ("receiver_id".into(), String::declaration()),
            ("method".into(), String::declaration()),
            ("args".into(), <Vec<u8>>::declaration()),
            ("deposit".into(), u128::declaration()),
            ("static_gas".into(), u64::declaration()),
            ("gas_weight".into(), u64::declaration()),
        ]);
        borsh::schema::add_definition(Self::declaration(), Definition::Struct { fields }, definitions);
        String::add_definitions_recursively(definitions);
        <Vec<u8>>::add_definitions_recursively(definitions);
        u128::add_definitions_recursively(definitions);
        u64::add_definitions_recursively(definitions);
    }

    fn declaration() -> borsh::schema::Declaration {
        "NearFlowCallDescriptor".into()
    }
}

impl CallDescriptor {
    /// Builds the near-sdk promise for this call.
    pub fn into_promise(self) -> Promise {
        Promise::new(self.receiver_id).function_call_weight(
            self.method,
            self.args,
            NearToken::from_yoctonear(self.deposit),
            Gas::from_gas(self.static_gas),
            GasWeight(self.gas_weight),
        )
    }

    /// Arguments decoded as JSON, for assertions in tests.
    pub fn args_json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.args).unwrap_or(serde_json::Value::Null)
    }
}

/// A typed cross-contract call returning `R`, serialized with `F`.
///
/// `.await` it inside a flow to get a [`CallResult<R>`], or
/// `Result<(), Reverted>` when `R` is `()`. Build one with a
/// [`#[near_flow::ext]`](macro@crate::ext) interface, or by hand with
/// [`Call::new`].
#[must_use = "a call does nothing unless it is `.await`ed, forwarded or detached"]
pub struct Call<R, F = Json> {
    descriptor: CallDescriptor,
    _marker: PhantomData<fn() -> (R, F)>,
}

impl<R, F> Call<R, F> {
    /// A call of `method` on `receiver_id` with already-serialized `args`.
    pub fn new(receiver_id: AccountId, method: impl Into<String>, args: Vec<u8>) -> Self {
        Self {
            descriptor: CallDescriptor {
                receiver_id,
                method: method.into(),
                args,
                deposit: 0,
                static_gas: config::DEFAULT_CALL_GAS.as_gas(),
                gas_weight: config::DEFAULT_CALL_WEIGHT,
            },
            _marker: PhantomData,
        }
    }

    /// Attaches a deposit.
    pub fn deposit(mut self, amount: NearToken) -> Self {
        self.descriptor.deposit = amount.as_yoctonear();
        self
    }

    /// Sets the static minimum gas (an override; by default calls rely on
    /// their gas weight).
    pub fn gas(mut self, gas: Gas) -> Self {
        self.descriptor.static_gas = gas.as_gas();
        self
    }

    /// Sets the NEP-264 weight used to share out unused gas.
    pub fn gas_weight(mut self, weight: u64) -> Self {
        self.descriptor.gas_weight = weight;
        self
    }

    /// Reinterprets the result as `R2` (for example to read a method that an
    /// interface declares loosely).
    pub fn returns<R2>(self) -> Call<R2, F> {
        Call { descriptor: self.descriptor, _marker: PhantomData }
    }

    /// The call as data.
    pub fn descriptor(&self) -> &CallDescriptor {
        &self.descriptor
    }

    /// Tail call: `return call.forward()` ends the flow and the caller
    /// receives the callee's result. Only valid in `return` / tail position
    /// of a flow.
    pub fn forward(self) -> Forwarded<R> {
        Forwarded { descriptor: self.descriptor, _marker: PhantomData }
    }

    /// Fire and forget. The call is scheduled from the current receipt and
    /// nothing waits for it.
    pub fn detach(self) {
        crate::__private::record_detached(&self.descriptor);
        self.descriptor.into_promise().detach();
    }
}

impl<R, F> Call<R, F> {
    /// Sets JSON arguments.
    pub fn args_json<A: serde::Serialize>(mut self, args: &A) -> Self {
        self.descriptor.args = serde_json::to_vec(args).expect("near-flow: failed to serialize JSON args");
        self
    }

    /// Sets Borsh arguments.
    pub fn args_borsh<A: BorshSerialize>(mut self, args: &A) -> Self {
        self.descriptor.args = borsh::to_vec(args).expect("near-flow: failed to serialize Borsh args");
        self
    }
}

impl<R, F> std::fmt::Debug for Call<R, F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Call").field(&self.descriptor).finish()
    }
}

/// The result of [`Call::forward`]; see there.
#[must_use = "use `return call.forward()` inside a flow"]
pub struct Forwarded<R> {
    pub(crate) descriptor: CallDescriptor,
    _marker: PhantomData<fn() -> R>,
}

/// Something a flow can `.await`: a call (see [`Call`]) or a [`Join`] of
/// awaitables.
pub trait Awaitable {
    /// What the flow resumes with.
    type Output;
    /// Appends the calls to schedule, in order.
    fn into_calls(self, out: &mut Vec<CallDescriptor>);
    /// Reads this awaitable's results, in the same order.
    fn resume(results: &mut dyn Iterator<Item = RawResult>) -> Self::Output;
}

/// A call whose return value is read: resolves to [`CallResult<R>`].
pub struct ValueCall<R, F>(Call<R, F>);

/// A call that returns nothing (`Call<()>`): the returned bytes are ignored,
/// so it resolves to `Result<(), Reverted>`.
pub struct UnitCall<F>(Call<(), F>);

impl<R: DecodeWith<F>, F> Awaitable for ValueCall<R, F> {
    type Output = CallResult<R>;

    fn into_calls(self, out: &mut Vec<CallDescriptor>) {
        out.push(self.0.descriptor);
    }

    fn resume(results: &mut dyn Iterator<Item = RawResult>) -> Self::Output {
        match next_result(results) {
            RawResult::Successful(bytes) => match R::decode_result(&bytes) {
                Some(v) => Ok(Ok(v)),
                None => Ok(Err(Unreadable::Undecodable { raw: bytes })),
            },
            RawResult::TooLong(len) => Ok(Err(Unreadable::TooLong(len))),
            RawResult::Failed => Err(Reverted),
        }
    }
}

impl<F> Awaitable for UnitCall<F> {
    type Output = Result<(), Reverted>;

    fn into_calls(self, out: &mut Vec<CallDescriptor>) {
        out.push(self.0.descriptor);
    }

    fn resume(results: &mut dyn Iterator<Item = RawResult>) -> Self::Output {
        match next_result(results) {
            RawResult::Failed => Err(Reverted),
            RawResult::Successful(_) | RawResult::TooLong(_) => Ok(()),
        }
    }
}

fn next_result(results: &mut dyn Iterator<Item = RawResult>) -> RawResult {
    results.next().unwrap_or_else(|| near_sdk::env::panic_str("near-flow: missing promise result"))
}

/// Chooses how an awaited operand resolves, at compile time (autoref
/// specialization): `Call<()>` → [`UnitCall`], `Call<R>` → [`ValueCall`],
/// any other [`Awaitable`] → itself. Used by generated code and `join!`.
#[doc(hidden)]
pub struct Pick<T>(std::cell::Cell<Option<T>>);

impl<T> Pick<T> {
    pub fn new(value: T) -> Self {
        Pick(std::cell::Cell::new(Some(value)))
    }
    fn take(&self) -> T {
        self.0.take().expect("near-flow: picked twice")
    }
}

#[doc(hidden)]
pub trait PickUnit {
    type Out;
    fn __flow_pick(&self) -> Self::Out;
}
impl<F> PickUnit for &&Pick<Call<(), F>> {
    type Out = UnitCall<F>;
    fn __flow_pick(&self) -> UnitCall<F> {
        UnitCall(self.take())
    }
}

#[doc(hidden)]
pub trait PickValue {
    type Out;
    fn __flow_pick(&self) -> Self::Out;
}
impl<R, F> PickValue for &Pick<Call<R, F>> {
    type Out = ValueCall<R, F>;
    fn __flow_pick(&self) -> ValueCall<R, F> {
        ValueCall(self.take())
    }
}

#[doc(hidden)]
pub trait PickOther {
    type Out;
    fn __flow_pick(&self) -> Self::Out;
}
impl<A: Awaitable> PickOther for Pick<A> {
    type Out = A;
    fn __flow_pick(&self) -> A {
        self.take()
    }
}

/// Several awaitables run in parallel; built by [`join!`](crate::join).
#[must_use = "a join does nothing unless it is `.await`ed"]
pub struct Join<T>(pub T);

macro_rules! impl_join {
    ($($name:ident)+) => {
        impl<$($name: Awaitable),+> Awaitable for Join<($($name,)+)> {
            type Output = ($($name::Output,)+);

            #[allow(non_snake_case)]
            fn into_calls(self, out: &mut Vec<CallDescriptor>) {
                let ($($name,)+) = self.0;
                $($name.into_calls(out);)+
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
