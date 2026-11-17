use std::mem::ManuallyDrop;
use std::ops::Deref;

use borsh::{BorshDeserialize, BorshSerialize};

use crate::__private::{deposit_guard, guard_drop_mode, DropMode};

/// How to undo an effect that has already committed (the saga pattern's
/// *compensating action*).
///
/// Implementing `Compensate` only declares the undo; it arms nothing. Wrap a
/// value in a [`Guard`] (with [`Compensate::guard`]) to arm it: a guard that
/// is still live when its flow ends is **kept** if the flow returns `Ok`, and
/// **compensated** if the flow returns `Err` or a later step panics.
///
/// `compensate` must not panic: after a panicking step it runs in the
/// finalizer, whose failure would leave the effect in place.
pub trait Compensate: BorshSerialize + BorshDeserialize + Sized + 'static {
    /// The contract whose state the compensation updates. Use `()` for
    /// compensations that only touch storage directly (as lock guards do).
    type Contract: 'static;

    /// When true, `compensate` also runs when the flow ends `Ok` (lock guards
    /// use this to release on every exit).
    const ON_OK: bool = false;

    fn compensate(self, contract: &mut Self::Contract);

    /// Arms the compensation: `Withdrawal { .. }.guard()`.
    fn guard(self) -> Guard<Self> {
        Guard::new(self)
    }
}

/// A value whose effect is undone automatically if its flow fails.
///
/// | Flow ends with | A guard that is still live is... |
/// | --- | --- |
/// | `Ok` | kept (unless [`Compensate::ON_OK`]) |
/// | `Err` | compensated, in the same receipt |
/// | a panic in a later step | compensated by the finalizer |
///
/// A guard is a local like any other: it travels across `.await`s in the
/// continuation. Keep it in scope until the flow ends. A guard that is not
/// used after an `.await` must be named with a leading underscore (`_w`), as
/// rustc's unused-variable lint suggests anyway: underscore-named locals are
/// always carried across `.await`s, like RAII guards in ordinary Rust.
///
/// The explicit resolutions are for the unusual cases: [`Guard::commit`]
/// ("`Err`, but keep the effect") and [`Guard::compensate`] ("`Ok`, but undo
/// it").
///
/// As a safety net, a guard dropped mid-flow without being resolved panics
/// in `Drop`; the step then fails and the finalizer compensates the guards
/// carried into it. A bug costs a failed transaction, never stuck funds.
pub struct Guard<T: Compensate> {
    value: ManuallyDrop<T>,
}

impl<T: Compensate> Guard<T> {
    pub fn new(value: T) -> Self {
        Self { value: ManuallyDrop::new(value) }
    }

    fn into_inner(self) -> T {
        let mut this = ManuallyDrop::new(self);
        // SAFETY: `this` is never dropped, so `value` is taken exactly once.
        unsafe { ManuallyDrop::take(&mut this.value) }
    }

    /// Keeps the effect, whatever the flow's outcome.
    pub fn commit(self) -> T {
        self.into_inner()
    }

    /// Undoes the effect now.
    pub fn compensate(self, contract: &mut T::Contract) {
        self.into_inner().compensate(contract)
    }
}

impl<T: Compensate> Deref for Guard<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T: Compensate + std::fmt::Debug> std::fmt::Debug for Guard<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Guard").field(&*self.value).finish()
    }
}

impl<T: Compensate> BorshSerialize for Guard<T> {
    fn serialize<W: std::io::Write>(&self, writer: &mut W) -> std::io::Result<()> {
        (*self.value).serialize(writer)
    }
}

impl<T: Compensate> BorshDeserialize for Guard<T> {
    fn deserialize_reader<Rd: std::io::Read>(reader: &mut Rd) -> std::io::Result<Self> {
        T::deserialize_reader(reader).map(Guard::new)
    }
}

impl<T: Compensate> Drop for Guard<T> {
    fn drop(&mut self) {
        match guard_drop_mode() {
            // The flow is ending (or a panicked step is being compensated):
            // hand the value to the registry, which keeps or compensates it
            // according to the outcome.
            DropMode::Exiting | DropMode::Aborting => {
                // SAFETY: `drop` runs once; `value` is not used afterwards.
                let value = unsafe { ManuallyDrop::take(&mut self.value) };
                deposit_guard(value);
            }
            DropMode::Running => {
                if std::thread::panicking() {
                    // Unwinding (native tests only): the step's changes are
                    // discarded and the finalizer path compensates.
                    return;
                }
                near_sdk::env::panic_str(&format!(
                    "near-flow: a `Guard<{}>` was dropped before its flow ended. Keep guards in \
                     scope until the flow returns (name one `_x` if it is not used after an \
                     `.await`), or resolve it with `.commit()` / `.compensate(..)`",
                    std::any::type_name::<T>()
                ));
            }
        }
    }
}
