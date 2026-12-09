# ADR 0003: Carried locals have a bounded size

- **Status:** Accepted; amended by [ADR 0006](0006-carried-values-carry-their-layout.md) (`MaxBorshSize::BORSH_LAYOUT`)
- **Date:** 2026-11-18
- **Amends:** [ADR 0002](0002-gas-never-underestimates.md), section C (oversized continuations); [ADR 0001](0001-near-flow.md), `Unreadable::Undecodable`, `join_at_most`'s result type and the schema hash

## Context

Every local used after an `.await` is carried to the next step in the continuation, one Borsh blob per local (ADR 0001, Continuation encoding). The blob's type is inferred from later use, so the macro never names it.

ADR 0002 caps the continuation (`max_continuation_len`, 16 KiB default) and charges the cap in the budget. When every carried local has a size known at compile time, the cap is checked then. Otherwise a continuation over its cap fails the flow at the `.await`, after the step's work has committed, and its compensation never runs:

```rust
pub async fn settle(&mut self, oracle: AccountId, orders: Vec<Order>) {
    self.debit(&orders);                                         // commits with this step
    let quote = ext_oracle::ext_awaitable(oracle).price().await; // `orders` is carried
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

- **Implemented for:** integers, `bool`, `char`, `()`, arrays, tuples, `Option<T>` (1 + `T`), `Result<T, E>` (1 + the larger), and the near-sdk types flows commonly carry: `AccountId` (4 + 64), `NearToken`, `Gas`, `PublicKey` (a `Vec<u8>` of a curve tag and the key: 4 + 1 + 1952, for ML-DSA-65 keys), `CryptoHash`, and `json_types`' `U128`, `U64`, `I128` and `I64`. near-flow's own result types (`Reverted`, `Unreadable`, `CallResult<T>`) implement it too (see below).
- **Not implemented for** `Vec`, `String`, `HashMap`, `BTreeMap`, `Base64VecU8` and the like: their size has no bound. A raw call result (`.raw()`, `.returns_raw()`) resolves to `Vec<u8>`, so carrying one needs a bounded type or the opt-out.
- **Derive:** `#[derive(MaxBorshSize)]` sums a struct's fields and takes 1 plus the largest variant for an enum. It follows Borsh's attributes: `#[borsh(skip)]` fields count 0, and a field with `serialize_with` needs an explicit `#[max_borsh_size(N)]`, since the derive can't see its output.

### The bounded types

`BoundedVec<T, const N: usize>`, `BoundedString<const N: usize>` (N bytes of UTF-8), `BoundedBTreeMap<K, V, const N: usize>` and `BoundedBTreeSet<T, const N: usize>`:

- they hold at most `N` items; construction is `TryFrom` the unbounded type, and growing methods (`try_push`, `try_insert`) return `Err` at capacity;
- they deref to the read-only view of the inner collection (`&[T]`, `&str`, `&BTreeMap`);
- their Borsh and serde encodings are the inner collection's, so they are wire-compatible with `Vec`, `String` and so on, and can be used directly as method arguments, where decoding enforces `N`;
- their bound is `4 + N · T::MAX_BORSH_SIZE` (with `K + V` for maps), and `4 + N` for strings.

The parameter order follows `[T; N]`, `heapless::Vec<T, N>` and `arrayvec::ArrayVec<T, CAP>`.

**They belong in a crate of their own**, with the trait and its derive, for example `borsh-bounded`. Nothing in them is specific to flows: any contract that stores or accepts bounded data can use them, and they have uses (bounded storage, bounded arguments) well beyond continuations. near-flow depends on the crate, implements the trait for its own types, and re-exports it. Keeping it separate also keeps its versioning independent of near-flow's.

### Values near-flow carries

Some carried values are near-flow's, not the user's, and they get bounded types too:

- **A bounded `for` loop's items** are carried in a `BoundedVec<T, N>` rather than a `Vec<T>`, with `N` the loop's `#[max_iterations]`, so a loop over bounded items stays carryable. A const bound works as well as a literal.
- **`join_at_most::<N, _>` resolves to `BoundedVec<A::Output, N>`**, so its results can be carried to a later step. This changes its public return type; near-flow has no release yet.
- **`Unreadable::Undecodable` keeps the result's length, not its bytes:** `Undecodable { len: usize }`, like `TooLong(usize)`. The bytes' only use was their length in the message. A result that failed to decode is rarely worth decoding again, and for debugging it is in the callee's execution outcome, which RPC and explorers show. This gives `CallResult<T>` a constant bound, so `let r = a.await; let s = b.await; match (r, s)` keeps compiling.

### What the macro checks

`__private::stash`, which serializes each carried local, requires `T: MaxBorshSize`. A carried `Vec<Order>` is then an ordinary trait error at the local's span, shown by `cargo check` and rust-analyzer, with a note naming the bounded types and the opt-out.

### The continuation's bound comes from its type

The continuation's size is derived from its type, not listed field by field, so a field added later can't be left out of the bound. `Continuation` derives `MaxBorshSize`, and every field has a bounded type. What varies from one `.await` to the next is a parameter:

```rust
#[derive(BorshSerialize, MaxBorshSize)]
pub struct Continuation<V, const CALLS: usize, const LABELS: usize, const NOTES: usize> {
    pub flow: u64,
    pub step: u16,
    pub schema: [u8; 8],
    pub reserve: u64,
    pub vars: V,                          // the carried locals
    pub caps: BoundedVec<u32, CALLS>,     // a result cap per awaited call
    pub trace: BoundedString<TRACE_ID_LEN>,
    pub labels: BoundedVec<Label, LABELS>,
    pub unlabelled: u16,                  // calls past the first LABELS
    pub notes: BoundedVec<Note, NOTES>,
    pub dropped_notes: u16,
}
```

- **`V` is `Carried<(A, B, ..)>`**, which encodes the locals as they are stored today, one length-prefixed blob each. Its bound is the count's prefix plus `4 + T::MAX_BORSH_SIZE` per local.
- **`CALLS`** is the call count the macro plans for that `.await`, the same figure it gives `check_calls`, so each `.await` pays only for its own calls.
- **The trace fields are present in every build**, empty without the `trace` feature (4 bytes each). Both builds therefore encode the same layout, so toggling `trace` on a redeploy changes nothing a flow in flight reads, and the bound reserves the trace fields' maximum in every build, as `__flow_note`'s gas is: a flow that fits without `trace` fits with it.
- **Trace data is small, since every build pays for its bound.** A `Label` is the callee's account id and a method name truncated to 64 bytes, about 140 bytes. Only the first `LABELS` calls of an `.await` are labelled, `min(CALLS, trace_labels)`, and the trace line names the rest as a count (`+120 more`). A `Note` is at most a trace line (512 bytes); at most `trace_notes` are carried, and the next trace line reports how many were dropped.
- **Both limits are the contract's to set:** `#[flows(trace_labels = 8, trace_notes = 4)]` are the defaults, which reserve about 1.1 KiB and 2 KiB of the continuation in every build.

Each `.await` then checks one expression:

```rust
fn __flow_fits<A: MaxBorshSize, B: MaxBorshSize>(_: &A, _: &B) {
    const { assert!(Continuation::<Carried<(A, B)>, PLANNED, LABELS, NOTES>::MAX_BORSH_SIZE <= MAX_CONTINUATION_LEN, "..") };
}
```

Like ADR 0001's `check_calls`, the `const` assertion fires only on a full build. The trait bound on `stash` catches the common mistake earlier. An `.await` carrying an opted-out local (below) gets no assertion, only the runtime check.

**One schema, two views.** The resume still decodes each local where it is used, so that rustc infers its type there. It reads the same bytes as `Continuation<RawVars, ..>`, whose `vars` are raw blobs. Two tests in near-flow keep the views together:
- the typed and raw forms encode the same value to identical bytes;
- a continuation filled to every bound encodes to exactly `MAX_BORSH_SIZE` bytes, so the derive can't underestimate.

**The derived bound is a real constraint, and the same in every build.** With the defaults, a `join_at_most::<128, _>` reserves 128 result caps and 8 labels, well under the 16 KiB cap. Raising `trace_labels` to 128 would reserve about 18 KiB and fail to compile with or without `trace`; the fix is a lower limit or a larger `max_continuation_len`.

**The schema hash covers the `#[flows(..)]` arguments.** `trace_labels` and `trace_notes` are bounds that decoding enforces, so a continuation written under one setting may not decode under another. Rather than judge which settings are compatible, every `#[flows(..)]` argument on the impl block becomes part of each flow's `SCHEMA_HASH`, alongside its signature and body (ADR 0001, Upgrades). Any change to them is a code change, and a continuation written before it is rejected with the clear "started by other code" error rather than a decode panic. Upgrades drain first, as for any other code change.

**The schema hash covers near-flow's format.** A near-flow upgrade can change how continuations and its other messages are encoded, or what their bounds are, without any change to the flow's code. near-flow keeps a `FORMAT_VERSION`, bumped whenever any message it encodes changes layout or bounds, and every `SCHEMA_HASH` includes it. A golden test guards the bump: it encodes one fixture of each message and compares the bytes with those recorded for the current `FORMAT_VERSION`, so changing an encoding fails near-flow's own CI until the version is bumped and the fixtures are recorded again. An upgrade that leaves the format alone rejects nothing, as with a compiler upgrade. `SCHEMA_HASH` is computed by `near-flow-macros` at compile time, so `FORMAT_VERSION` is defined there and re-exported by `near-flow`, which depends on the macro crate at an exact `=` version so the two can't drift; the golden test lives in `near-flow` and checks the re-exported value.

*As implemented*, the continuation that is written and read and the bounded one are two instantiations of one generic struct, so their fields can't drift apart; `FinalizeArgs` and `WrapArgs` bound their trace fields and derive their bounds; `__flow_note`'s line is cut to one trace line. `FlowOutcome` embeds the flow's result, which has no bound yet (ADR 0002, outside the guarantee).

**The same rule applies to every message near-flow encodes**: resume and finalizer arguments, `FlowOutcome` and `__flow_note`'s arguments each derive their bound, which ADR 0002's argument caps then use instead of a figure kept by hand. Where a message embeds a user value, such as a flow's return value, its bound comes from that type when it implements the trait, and from ADR 0002's cap otherwise.

With every local bounded, ADR 0002's runtime continuation check can't fire, and C charges decoding at the continuation's real bound rather than at the cap, so budgets shrink as well.

### The opt-out

`#[flow(unbounded)]` on the `let` that declares a local, or on a flow parameter, removes the bound for that local only. *As implemented*, the mark applies to a name, so a name it marks must be bound once in the flow: shadowing it, or binding it in another branch, is a compile error asking for another name. The macro strips it from the generated entry method, so `#[near]` never sees it. The continuation then keeps ADR 0002's runtime check and its consequence: the flow fails at the `.await` with the step committed. A step carrying an unbounded local still gets ADR 0002's compile warning, so the opt-out stays visible.

### Entry arguments

A flow taking `orders: Vec<Order>` and carrying it can take `orders: BoundedVec<Order, 20>` instead: decoding the arguments enforces the bound before any step runs, so an oversized input is rejected with nothing committed. For correctness, this replaces the length check ADR 0001 recommends before a bounded `for` loop or `join_at_most` over input. Not quite for gas: JSON arguments are parsed in full, and paid for, before the bound rejects them.

## Consequences

- Flows carrying collections or strings across an `.await` must change: a bounded type, a smaller value (an id, a count), or the opt-out. This is invasive by design: each one is a place where a step could fail after committing.
- The bound is in the type, so it's visible in the flow's signature and in its ABI.
- A new crate to maintain, though small: one trait, a derive and four wrappers.
- Users' own types need `#[derive(MaxBorshSize)]` to be carried. Types from other crates without the impl need a newtype or the opt-out.

## Alternatives considered

- **Keep the warning (ADR 0002 as written).** It leaves the commit-then-fail case reachable with nothing more than a warning.
- **Borsh's `max_serialized_size::<T>()`.** It exists, built on `BorshSchema`, but it is a runtime function behind an unstable feature, it can't be used in a const assertion, and it reports `Vec` and `String` as unbounded, so wrappers would be needed anyway.
- **Parity's `MaxEncodedLen` and `bounded-collections`.** The same design for SCALE, which Substrate uses to bound storage and proof size, and the precedent for this ADR. Its bounds are SCALE's and its collections carry type-level `Get<u32>` bounds; a Borsh crate with const generics fits NEAR better.
- **Trace fields typed `()` in plain builds.** Plain builds would reserve nothing for trace data, but turning on `trace` could then stop a flow compiling, exactly when someone wants to debug it, and toggling it on a redeploy would change the encoding without changing the schema hash.
- **Labelling every call.** 128 labels are about 18 KiB, over the default cap, and every build reserves for them.
- **Decoding near-flow's own bounded fields leniently on read**, so that changing a limit can't make a continuation unreadable. It would need a judgement of which setting changes are compatible, where ADR 0001's rule is that a code change never is.
- **Adding a hand-kept overhead figure for near-flow's own fields.** Every new field would need remembering in a separate sum, and one forgotten field makes the bound an underestimate. Deriving the bound from `Continuation`'s type makes an unbounded field a compile error in near-flow itself.
- **Checking sizes at run time before the step's first side effect.** The values don't exist yet when the step starts.
- **Panicking at the `.await` instead of failing the flow.** That reverts the step's own work, but earlier steps stay committed and their compensation still doesn't run.
- **Storing large continuations in contract state (`#[flow(stored)]`).** It lifts the argument cap but not the gas: loading and storing are charged per byte, so the budget still needs a bound.

## Open questions

- [ ] The crate's name, and whether it lives in this repository's workspace or its own.
- [x] Should `BoundedString<N>` count bytes or characters? Bytes: the bound is exact and is what decoding enforces, where a character count would still need a 4× byte bound.
- [ ] Should the opt-out be per local only, or also per flow?

## Rollout

1. The crate: trait, derive, impls for std and near-sdk types, the four wrappers.
2. near-flow: implement the trait for its own types, `Undecodable { len }`, bounded `for` buffers and `join_at_most` results, `stash`'s bound, the opt-out.
3. `Continuation<V, CALLS, LABELS, NOTES>` and near-flow's other messages derive their bounds; trace fields in every build, with `trace_labels` and `trace_notes`; the typed and raw views, and the two tests that keep them together; the per-`.await` assertion; the `#[flows(..)]` arguments and `FORMAT_VERSION` in `SCHEMA_HASH`, with the golden test.
4. ADR 0002's C charges decoding at the continuation's bound when every local is bounded.

1 to 3 shipped in #21, with `Continuation<V, W, LABELS, NOTES>` taking the call count from the awaited type (`Awaitable::MAX_CALLS`). 4, and the runtime check for opted-out locals, are in #22.
