# ADR 0006: Carried values carry their layout

- **Status:** Accepted; amended by [ADR 0009](0009-no-locks.md) (no locks)
- **Date:** 2026-12-04
- **Amends:** [ADR 0005](0005-flow-compatibility-is-declared.md), "When to bump `schema_version`" and the deferred layout hash; [ADR 0003](0003-bounded-carried-locals.md), `MaxBorshSize`

## Context

ADR 0005 limits the schema hash to the tokens the `#[flow]` macro sees, and leaves changes outside a flow to the developer. `drain::assert_drained()` makes that matter only for deploys that skip it. For those, the first case ADR 0005 asks the developer to catch is the commonest: a type that a flow carries across an `.await` changes its encoding. ADR 0004's `Order` example is one: it gains `fee: u128`. Relying on reviewers to remember a `schema_version` bump for it is fragile.

The macro can't see those types. Carried locals' types are inferred, and `Order` is defined elsewhere. rustc can see them, though. Since ADR 0003, every bounded carried local implements `MaxBorshSize`, and each `.await` binds the list of its carried types (`CarriedWitness`/`CarriedList`) to check its continuation's size at compile time.

## Decision

**Every `.await` mixes a hash of what it carries into the continuation's existing `schema`, and the resume checks it before decoding anything.**

- **`MaxBorshSize::BORSH_LAYOUT: u64`** is a new required associated constant: a hash of the shape of the type's encoding.
  - `#[derive(MaxBorshSize)]` computes it from each encoded field's name and `BORSH_LAYOUT`, in order. For an enum, it also covers each variant's name and explicit discriminant (as written, and its value), and `#[borsh(use_discriminant = ..)]`. A `#[borsh(skip)]` field doesn't count. A field with a written bound (`serialize_with`) counts by its name, its type as written and its bound: what its serializer writes isn't seen.
  - borsh-bounded's own impls give one per type, named by a literal so that no toolchain prints it differently. A `Box<T>` has `T`'s layout. The bounded collections have the unbounded collection's layout, without the capacity, which isn't part of the encoding.
  - A hand-written impl writes it with `borsh_bounded::layout(name, parts)` (re-exported as `near_flow::layout`), and must change it when its encoding changes. A missing constant is a compile error, so no existing impl silently gets a default.
- **`CarriedTypes::LAYOUT`** composes the layouts of an `.await`'s carried locals, in order.
- **The schema:** `FlowMeta::schema(step, layout)` is the step's code hash mixed with that layout. `await_exit` writes it into the continuation, and `check_layout` computes the same from the resuming code's carried types and compares, before any local is restored. A mismatch fails the step with "started by other code, or carries values of other types", as a code change does.
- **Unbounded locals:** a `#[flow(unbounded)]` local has no layout, so an `.await`'s layout covers only the locals it carries with a bound. Their positions among the unbounded ones are fixed by the flow's code, which the code hash covers. (The first version passed no layout at all for an `.await` carrying an unbounded local, leaving its bounded locals unchecked.)

The continuation's encoding doesn't change: no byte is added, and `FORMAT_VERSION` stays. The schema of every `.await` that carries only bounded locals does change, though, so continuations written by an earlier near-flow fail after the upgrade: adopting this version, like any near-flow upgrade, needs `drain::assert_drained`. Field names are hashed, so swapping two fields of the same type is refused, and so is a rename. The rename is a needless rejection, but it happens only on a deploy that skipped the drain.

### When to bump `schema_version`, amended

A contract that deploys without `assert_drained` no longer bumps `schema_version` for a derived carried type's encoding change. It still bumps it for:
- an encoding change the layout can't see: a hand-written Borsh or `MaxBorshSize` impl whose `BORSH_LAYOUT` wasn't changed, a dependency type whose impl borsh-bounded writes (near-sdk's, after a near-sdk upgrade), or a `serialize_with` function;
- any change to what an `.await` carries when it also carries a `#[flow(unbounded)]` local;
- a change of meaning without a change of type;
- a change to code a flow runs before an `.await` and relies on after it.

## Consequences

- The commonest incompatible change outside a flow is caught automatically, and only for the flows whose carried types changed.
- `MaxBorshSize` gains a required constant. Hand-written impls outside near-flow and borsh-bounded fail to compile until they add one.
- **Cost, measured on the example contracts against `main` (release builds; gas profiled with no margin, where two runs of the same build differ by under 1 Ggas per receipt):**
  - Wasm, as deployed (release builds without profiling): the exchange contract grew by 445 bytes (0.17%), and the probe by 577 (0.16%). The lockfiles' `code_size` is the profiling build's.
  - Each finalizer costs 0.48 Ggas (0.1%) more, which is loading the larger code. Calls run other contracts' code, which this doesn't change; their bounds moved by at most 4.5 Ggas, as the storage effect below.
  - A receipt's own code costs one hash of about 22 bytes more at each `.await` and resume. By the receipts' gas profiles, that is 0.5 to 1.3 Ggas more Wasm instructions, besides the 0.48 Ggas of loading.
  - The exchange's profiled bounds rose by up to 28 Ggas (1.6%), but not from code. The worst sample of a few receipts walked more storage trie nodes for the same 7 reads, 11 more in the worst case (2.28 Ggas each cached, 4.56 uncached). How deep a key sits depends on the state around it, including the randomly named accounts the sandbox tests create. near-flow's keys and its reads and writes are the same on both branches. The profiler keeps the worst sample, so variation like this lands in the bounds; the 0.25 Tgas minimum margin covers it.
  - The `layout_hash` keys in `flow-gas.lock` changed, since each resume's code now names the layout, so the lockfiles were profiled again.

## Alternatives considered

- **Hashing borsh's `BorshSchema`.** borsh already describes a type's encoding, and it tracks its own attributes, so near-flow wouldn't have to. But it is a poor fit here:
  - Its description is built at run time, into a `BTreeMap` of names and definitions, so the hash would have to be computed in Wasm on every resume. That costs gas, plus code size, which is also charged on every load. `BORSH_LAYOUT` is a constant the compiler computes.
  - It sits behind borsh's `unstable__schema` feature.
  - Every carried type, near-sdk's and third parties' included, would need a second derive besides `MaxBorshSize`, which already reads borsh's attributes for the size bound.
- **A tag per carried local.** It gives the same detection with 4 to 8 bytes per local in every continuation, against `max_continuation_len`.
- **A separate layout field in the continuation.** It allows a more specific error message, at 8 bytes per continuation and a `FORMAT_VERSION` bump.
- **The tag in the resume method's name** (`__flow_<name>_resume_<hash>`). It can't hold a layout, since method names are fixed when the macro runs, before rustc knows the carried types. The finalizer's name would have to stay stable to release locks, and callers would see "method not found" instead of the reason.
- **Layouts without field names.** Renames would then be accepted, but so would swapping two fields of the same type, which decodes to wrong values silently.
- **A default `BORSH_LAYOUT`** (from `MAX_BORSH_SIZE`, say). It would keep hand-written impls compiling, but it would hide that their changes aren't detected.

## Rollout

1. `BORSH_LAYOUT` on `MaxBorshSize`, in the derive and every built-in impl, with tests of which changes alter it.
2. `CarriedTypes::LAYOUT`, `FlowMeta::schema`, and the layout passed to `await_exit` and `check_layout`, with a macro test that bounded and unbounded `.await`s pass it.
3. Re-profile the example lockfiles. Update ADR 0005's status, and the README's rule for when to bump `schema_version`.
