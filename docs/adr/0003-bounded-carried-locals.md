# ADR 0003: Carried locals have a bounded size

- **Status:** Proposed
- **Date:** 2026-11-18
- **Amends:** [ADR 0002](0002-gas-never-underestimates.md), section C (oversized continuations)

## Context

Every local used after an `.await` is carried to the next step in the continuation, one Borsh blob per local (ADR 0001, Continuation encoding). The blob's type is inferred from later use, so the macro never names it.

ADR 0002 caps the continuation (`max_continuation_len`, 16 KiB default) and charges the cap in the budget. When every carried local has a size known at compile time, the cap is checked then. Otherwise a continuation over its cap fails the flow at the `.await`, after the step's work has committed, and its compensation never runs:

```rust
pub fn settle(&mut self, orders: Vec<Order>) {
    self.debit(&orders);                                   // commits with this step
    let quote = ext_oracle::ext_awaitable(o).price().await; // `orders` is carried
    for order in orders { .. }
}
```

A large enough `orders` fails at that `.await` with the debit kept. ADR 0002 gives a warning naming the unbounded locals. A warning is easy to ignore, and the failure it describes is the hidden kind ADR 0002 exists to remove.

## Decision

**A carried local whose type has no maximum serialized size is a compile error.** The fix it points to is a size-bounded type; an explicit opt-out keeps today's runtime check.

### The trait

```rust
pub trait MaxBorshSize {
    /// The most bytes `borsh::to_vec(&value)` can return for any value of this type.
    const MAX_BORSH_SIZE: usize;
}
```

An associated const rather than a function: every bound below is in the type, so the size is a constant and can be checked at compile time. Sums and products saturate, so an absurd bound reports the cap rather than overflowing.

- **Implemented for:** integers, `bool`, `char`, `()`, arrays, tuples, `Option<T>` (1 + `T`), `Result<T, E>` (1 + the larger), and the near-sdk types flows commonly carry: `AccountId` (4 + 64), `NearToken`, `Gas`, `PublicKey`, `CryptoHash`. near-flow's own result types (`Reverted`, `Unreadable`) implement it too.
- **Not implemented for** `Vec`, `String`, `HashMap`, `BTreeMap` and the like: their size has no bound.
- **Derive:** `#[derive(MaxBorshSize)]` sums a struct's fields and takes 1 plus the largest variant for an enum. It follows Borsh's attributes: `#[borsh(skip)]` fields count 0, and a field with `serialize_with` needs an explicit `#[max_borsh_size(N)]`, since the derive can't see its output.

### The bounded types

`BoundedVec<T, const N: usize>`, `BoundedString<const N: usize>` (N bytes of UTF-8), `BoundedBTreeMap<K, V, const N: usize>` and `BoundedBTreeSet<T, const N: usize>`:

- they hold at most `N` items; construction is `TryFrom` the unbounded type, and growing methods (`try_push`, `try_insert`) return `Err` at capacity;
- they deref to the read-only view of the inner collection (`&[T]`, `&str`, `&BTreeMap`);
- their Borsh and serde encodings are the inner collection's, so they are wire-compatible with `Vec`, `String` and so on, and can be used directly as method arguments, where decoding enforces `N`;
- their bound is `4 + N · T::MAX_BORSH_SIZE` (with `K + V` for maps), and `4 + N` for strings.

The parameter order follows `[T; N]`, `heapless::Vec<T, N>` and `arrayvec::ArrayVec<T, CAP>`.

**They belong in a crate of their own**, with the trait and its derive, for example `borsh-bounded`. Nothing in them is specific to flows: any contract that stores or accepts bounded data can use them, and they have uses (bounded storage, bounded arguments) well beyond continuations. near-flow depends on the crate, implements the trait for its own types, and re-exports it. Keeping it separate also keeps its versioning independent of near-flow's.

### What the macro checks

`__private::stash`, which serializes each carried local, requires `T: MaxBorshSize`. A carried `Vec<Order>` is then an ordinary trait error at the local's span, shown by `cargo check` and rust-analyzer, with a note naming the bounded types and the opt-out.

The continuation's total is checked by one generated generic function per `.await`, taking each carried local by reference:

```rust
fn __flow_fits<A: MaxBorshSize, B: MaxBorshSize>(_: &A, _: &B) {
    const { assert!(A::MAX_BORSH_SIZE.saturating_add(B::MAX_BORSH_SIZE) <= MAX_CONTINUATION_LEN, "..") };
}
```

Like ADR 0001's `check_calls`, the `const` assertion fires only on a full build. The trait bound catches the common mistake earlier.

With every local bounded, ADR 0002's runtime continuation check can't fire, and C charges decoding at the continuation's real bound rather than at the cap, so budgets shrink as well.

### The opt-out

`#[flow::unbounded]` on the `let` that declares a local, or on a flow parameter, removes the bound for that local only. The continuation then keeps ADR 0002's runtime check and its consequence: the flow fails at the `.await` with the step committed. A step carrying an unbounded local still gets ADR 0002's compile warning, so the opt-out stays visible.

### Entry arguments

A flow taking `orders: Vec<Order>` and carrying it can take `orders: BoundedVec<Order, 20>` instead: decoding the arguments enforces the bound before any step runs, so an oversized input is rejected with nothing committed. This replaces the length check ADR 0001 recommends before a bounded `for` loop or `join_at_most` over input.

## Consequences

- Flows carrying collections or strings across an `.await` must change: a bounded type, a smaller value (an id, a count), or the opt-out. This is invasive by design: each one is a place where a step could fail after committing.
- The bound is in the type, so it's visible in the flow's signature and in its ABI.
- A new crate to maintain, though small: one trait, a derive and four wrappers.
- Users' own types need `#[derive(MaxBorshSize)]` to be carried. Types from other crates without the impl need a newtype or the opt-out.

## Alternatives considered

- **Keep the warning (ADR 0002 as written).** It leaves the commit-then-fail case reachable with nothing more than a warning.
- **Borsh's `max_serialized_size::<T>()`.** It exists, built on `BorshSchema`, but it is a runtime function behind an unstable feature, it can't be used in a const assertion, and it reports `Vec` and `String` as unbounded, so wrappers would be needed anyway.
- **Parity's `MaxEncodedLen` and `bounded-collections`.** The same design for SCALE, which Substrate uses to bound storage and proof size, and the precedent for this ADR. Its bounds are SCALE's and its collections carry type-level `Get<u32>` bounds; a Borsh crate with const generics fits NEAR better.
- **Checking sizes at run time before the step's first side effect.** The values don't exist yet when the step starts.
- **Panicking at the `.await` instead of failing the flow.** That reverts the step's own work, but earlier steps stay committed and their compensation still doesn't run.
- **Storing large continuations in contract state (`#[flow(stored)]`).** It lifts the argument cap but not the gas: loading and storing are charged per byte, so the budget still needs a bound.

## Open questions

- [ ] The crate's name, and whether it lives in this repository's workspace or its own.
- [ ] Should `BoundedString<N>` count bytes or characters? Bytes give the exact bound; characters are what users usually mean.
- [ ] Should the opt-out be per local only, or also per flow?

## Rollout

1. The crate: trait, derive, impls for std and near-sdk types, the four wrappers.
2. near-flow: implement the trait for its own types, require it in `stash`, the per-`.await` sum check, the opt-out.
3. ADR 0002's C charges decoding at the continuation's bound when every local is bounded.
