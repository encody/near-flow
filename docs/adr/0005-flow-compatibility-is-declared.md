# ADR 0005: Flow compatibility outside the flow is declared, not fingerprinted

- **Status:** Accepted; amended by [ADR 0006](0006-carried-values-carry-their-layout.md) and [ADR 0009](0009-no-locks.md) (no locks)
- **Date:** 2026-12-04
- **Supersedes:** [ADR 0004](0004-schema-hash-covers-the-crate.md)
- **Amends:** [ADR 0001](0001-near-flow.md), section Upgrades (strict detection)

## Context

A continuation may resume only the code that created it (ADR 0001, Upgrades). Its schema hash covers the flow's signature and body and the step's number; ADR 0003 adds the `#[flow(..)]` arguments and near-flow's `FORMAT_VERSION`. ADR 0004 then extended it to the contract crate's whole source, so that changes outside a flow (a carried type defined elsewhere, a helper, a dependency) would also reject old continuations.

Implementing ADR 0004 showed the cost of that extension. To hash "the crate's source" without help from Cargo, the `#[flow]` macro has to work out the build's inputs itself:
- **Cargo's rules:** the workspace root, `exclude` vs. `members`, which `Cargo.lock` counts, `workspace = true` in another workspace, `[patch]`, target dependencies as features, and `.cargo/config` precedence and search.
- **rustc's view of the files:** symlinks, directory order, and newly added files, which `include_bytes!` tracking can't see.

Two review rounds found more than a dozen bugs of these kinds, and each fix exposed more. The macro can never match exactly what Cargo and rustc read.

A fingerprint computed after compiling avoids that, but needs build tooling: a first build, a hash of its Wasm, then a second build with the hash passed in. cargo-near has no hooks for this. It could be done with a `cargo near-flow build` wrapper around the `cargo-near-build` library, plus a `bash -c` `container_build_command` for reproducible builds. Every contract would then build twice and through our tooling. The Wasm embeds NEP-330 metadata, so every commit would change the hash. So would every toolchain upgrade, against ADR 0001.

Against those costs, the benefit is narrow. The hash only matters when a deploy skipped the drain (ADR 0004, Context). Within that, it adds protection only when the change lies outside the flow's own code, and old bytes still decode under the new code. A carried type that gains or loses a field fails to decode: Borsh rejects missing and leftover bytes, and `Witness::restore` panics, which fails the step as a hash mismatch does. The remaining case is a type that keeps its encoded size but changes meaning, such as two same-typed fields swapped. In return, a contract-wide fingerprint rejects every flow in flight on any change, including a comment, a test dependency's bump or an emergency hotfix deployed without a drain.

## Prior art

- **Hand-kept versions with tooling to catch mistakes** are how Substrate handles runtime upgrades: `spec_version` per runtime, `StorageVersion` per pallet ([Substrate upgrades](https://docs.substrate.io/main-docs/build/upgrade)). ADR 0003's `FORMAT_VERSION` already follows this pattern for near-flow's own messages.
- **Temporal's patches** and **Azure Durable Functions' orchestration versions** let the developer declare which in-flight runs new code can continue. ADR 0001 names this family as the leading candidate for v0.3's long waits.
- ADR 0004's other prior art (Temporal build IDs, type-structure hashes, NEP-330) still describes the alternatives below.

## Decision

**The schema hash covers only what the `#[flow]` macro is given as tokens, plus a version the developer controls.** Nothing is read from files or the build environment.

Each step's schema hash is the hash of:
- near-flow's `FORMAT_VERSION` (ADR 0003);
- every `#[flow(..)]` argument on the impl block (ADR 0003), `schema_version` included, as `key = value` pairs sorted by key, with numbers by value: reordering the arguments or writing `01` for `1` changes nothing. An argument given twice is a compile error. ADR 0002's `warn_budget_above` and `report_gas_above` are left out: they set a compile warning and a report threshold, and change nothing a continuation resumes, so tuning them rejects nothing in flight;
- the flow's name, signature and body, and the step's number (ADR 0001).

Tokens are hashed canonically: each token's own text, with spacing set only by the tokens. `TokenStream`'s printed form, whose spacing may change between toolchains, is not used. So a compiler upgrade alone rejects nothing, as ADR 0001 requires.

### `#[flow(schema_version = N)]`

`schema_version = N`, a `u32`, is a new optional `#[flow(..)]` argument. It is named for what it changes, the schema hash, so it isn't mistaken for the crate's Cargo version or near-flow's `FORMAT_VERSION`. Like the other arguments, it is part of every step's schema hash on that impl block, so adding it or changing it rejects every continuation those flows wrote before. It means nothing else.

The developer bumps it when a change outside a flow makes continuations written before unsafe to resume. Examples:
- a carried type's fields, their order or their meaning change;
- a hand-written `BorshSerialize` or `BorshDeserialize` impl for a carried type changes;
- a helper or constant a flow depends on across an `.await` changes meaning.

| A change to | Rejects old continuations |
|---|---|
| A flow's signature or body | Automatically, that flow's |
| `#[flow(..)]` arguments | Automatically, the impl block's flows |
| near-flow's encoding (`FORMAT_VERSION`) | Automatically, every flow |
| Anything else: types, helpers, dependencies, build settings | Only if the developer bumps `schema_version` |

### Upgrades

The procedure is ADR 0001's (drain, deploy, stop the drain) with one addition: **the deploy is checked.** `near_flow::drain::assert_drained()` panics unless a drain is in progress and no flow is in flight, stuck ones included (they must be abandoned first). The contract calls it from a migration method in the new code, then `drain::stop()`, and the upgrade deploys the new code and calls that method in one transaction. A NEAR transaction's actions succeed or fail together, so a deploy while flows are in flight is undone and the old code stays; a sandbox test deploys other code with a refusing `migrate` and checks that the account's code didn't change. Stopping the drain in the same call means a successful upgrade can't leave the contract refusing flows.

`assert_drained` runs in the new code on records the old code wrote, so it doesn't rely on decoding them: while the key at the head of the list of flows in flight exists, it refuses, listing the flows it can read. Every version keeps that key at one name, and it exists exactly while a flow is in flight. The records' encoding is also in near-flow's golden format test, so a change to it needs a `FORMAT_VERSION` bump.

near-flow doesn't enforce this beyond providing the function: a deploy without the call, such as a plain `near deploy` with the account's key, isn't checked. The function's docs, the `drain` module docs and the README state that it is required for a safe upgrade, and the example contract's `migrate` shows it.

### When to bump `schema_version`

Only a contract that deploys without `assert_drained`, or whose flows can outlast a drain (v0.3's long waits), needs `schema_version`. Such a contract bumps it whenever a change outside its flows:

1. **changes the encoding of anything a flow carries across an `.await`:** a carried type's fields or variants, their order or types, a hand-written Borsh impl, a type alias, or a dependency upgrade that changes a carried type;
2. **changes what a carried value means without changing its type:** units, the meaning of an index or of an enum variant;
3. **changes code a flow runs before an `.await` and relies on after it,** such as a helper that now reserves a balance that the code after the `.await` releases.

A change inside a flow, to the `#[flow(..)]` arguments or to near-flow's encoding needs no bump: it changes the hash by itself.

### Kept from ADR 0004's implementation

- canonical token hashing, which also fixes the flow-code hash's dependence on `TokenStream` spacing;
- `FlowRun::continue_on_other_code()` in the tester, and the test that a resume then fails with "started by other code".

## Consequences

- An upgrade that follows the documented procedure can't deploy while flows are in flight, so `schema_version` matters only to contracts that deploy another way.
- A change outside every flow, if deployed without a drain, no longer fails the flows in flight. An emergency hotfix keeps in-flight flows running.
- A forgotten bump on an incompatible change outside a flow can resume old continuations on new code. Most such changes still fail to decode and fail the step, releasing its locks. A same-size change of meaning runs on wrong values. This is the same risk as a forgotten `spec_version` bump in Substrate, and it exists only when the drain was skipped too.
- There is no build wrapper, no file walk and no rebuild tracking beyond `flow-gas.lock`. Builds and reproducible builds are unaffected by near-flow.
- v0.3's long waits outlast drains, so their versioning will build on this: a declared version is the starting point for per-flow versions or patches.

## Alternatives considered

- **Hash the crate's source (ADR 0004).** It re-implements Cargo's rules for which files and settings reach the build, and keeps finding cases it gets wrong (Context). It also rejects every flow on any change.
- **Hash the first build's Wasm, with a build wrapper.** This is complete and simple to compute, but every build has to go through near-flow's tooling, including cargo-near's reproducible-build container. A build without the wrapper silently gets no hash. The hash also changes with every commit (NEP-330 metadata) and every toolchain upgrade.
- **`build.rs` and `cargo metadata`.** Cargo answers the workspace questions, but there's still a file walk, and every contract needs a build script.
- **A layout hash through `MaxBorshSize`.** Carried locals already implement `MaxBorshSize` (ADR 0003), so it could carry a hash of each type's structure, composed as `MAX_SIZE` is. It would catch a carried type gaining a field without a bump. It is deferred: it is invisible to the developer and misses hand-written impls and helpers. It can be added later without changing `schema_version`.
- **Per-flow versions, `#[flow(schema_version = N)]`.** Finer than the impl block, so fewer flows rejected. It is deferred to the `#[flow(..)]` options planned with v0.3.
- **No developer version at all.** It leaves no way to declare an incompatible change outside a flow, short of editing the flow.

## Rollout

1. Remove the source walk, the feature hash and source tracking from `#[flow]`.
2. Add `schema_version = N` to `#[flow(..)]`, with tests that adding or changing it changes every step's hash.
3. Add `drain::assert_drained()`, with tests (including one with records it can't decode, and a sandbox test that a refused upgrade is undone), and a `migrate` method in the example contract that calls it and then `drain::stop()`.
4. Mark ADR 0004 superseded, and document the checked deploy and when to bump `schema_version` in the README's Upgrades section.
