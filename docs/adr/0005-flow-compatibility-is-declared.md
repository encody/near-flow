# ADR 0005: Flow compatibility outside the flow is declared, not fingerprinted

- **Status:** Proposed
- **Date:** 2026-12-04
- **Supersedes:** [ADR 0004](0004-schema-hash-covers-the-crate.md)
- **Amends:** [ADR 0001](0001-near-flow.md), section Upgrades (strict detection)

## Context

A continuation may resume only the code that created it (ADR 0001, Upgrades). Its `SCHEMA_HASH` covers the flow's signature and body and the step's number; ADR 0003 adds the `#[flows(..)]` arguments and near-flow's `FORMAT_VERSION`. ADR 0004 then extended it to the contract crate's whole source, so that changes outside a flow (a carried type defined elsewhere, a helper, a dependency) would also reject old continuations.

Implementing ADR 0004 showed the cost of that extension. To hash "the crate's source" without help from Cargo, the `#[flows]` macro has to work out the build's inputs itself:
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

**`SCHEMA_HASH` covers only what the `#[flows]` macro is given as tokens, plus a version the developer controls.** Nothing is read from files or the build environment.

Each step's `SCHEMA_HASH` is the hash of:
- near-flow's `FORMAT_VERSION` (ADR 0003);
- every `#[flows(..)]` argument on the impl block (ADR 0003), `version` included;
- the flow's name, signature and body, and the step's number (ADR 0001).

Tokens are hashed canonically: each token's own text, with spacing set only by the tokens. `TokenStream`'s printed form, whose spacing may change between toolchains, is not used. So a compiler upgrade alone rejects nothing, as ADR 0001 requires.

### `#[flows(version = N)]`

`version = N`, a `u32`, is a new optional `#[flows(..)]` argument. Like every argument, it is part of every step's `SCHEMA_HASH` on that impl block, so adding it or changing it rejects every continuation those flows wrote before. It means nothing else.

The developer bumps it when a change outside a flow makes continuations written before unsafe to resume. Examples:
- a carried type's fields, their order or their meaning change;
- a hand-written `BorshSerialize` or `BorshDeserialize` impl for a carried type changes;
- a helper or constant a flow depends on across an `.await` changes meaning.

| A change to | Rejects old continuations |
|---|---|
| A flow's signature or body | Automatically, that flow's |
| `#[flows(..)]` arguments | Automatically, the impl block's flows |
| near-flow's encoding (`FORMAT_VERSION`) | Automatically, every flow |
| Anything else: types, helpers, dependencies, build settings | Only if the developer bumps `version` |

### Upgrades

The procedure is unchanged: drain, deploy, stop the drain (ADR 0001). The hash remains a backstop for a deploy that skipped the drain. When a drain can't be done, the developer reviews the change and bumps `version` if old continuations aren't safe.

### Kept from ADR 0004's implementation

- canonical token hashing, which also fixes the flow-code hash's dependence on `TokenStream` spacing;
- `FlowRun::continue_on_other_code()` in the tester, and the test that a resume then fails with "started by other code".

## Consequences

- A change outside every flow, if deployed without a drain, no longer fails the flows in flight. An emergency hotfix keeps in-flight flows running.
- A forgotten bump on an incompatible change outside a flow can resume old continuations on new code. Most such changes still fail to decode and fail the step, releasing its locks. A same-size change of meaning runs on wrong values. This is the same risk as a forgotten `spec_version` bump in Substrate, and it exists only when the drain was skipped too.
- There is no build wrapper, no file walk and no rebuild tracking beyond `flow-gas.lock`. Builds and reproducible builds are unaffected by near-flow.
- v0.3's long waits outlast drains, so their versioning will build on this: a declared version is the starting point for per-flow versions or patches.

## Alternatives considered

- **Hash the crate's source (ADR 0004).** It re-implements Cargo's rules for which files and settings reach the build, and keeps finding cases it gets wrong (Context). It also rejects every flow on any change.
- **Hash the first build's Wasm, with a build wrapper.** This is complete and simple to compute, but every build has to go through near-flow's tooling, including cargo-near's reproducible-build container. A build without the wrapper silently gets no hash. The hash also changes with every commit (NEP-330 metadata) and every toolchain upgrade.
- **`build.rs` and `cargo metadata`.** Cargo answers the workspace questions, but there's still a file walk, and every contract needs a build script.
- **A layout hash through `MaxBorshSize`.** Carried locals already implement `MaxBorshSize` (ADR 0003), so it could carry a hash of each type's structure, composed as `MAX_SIZE` is. It would catch a carried type gaining a field without a bump. It is deferred: it is invisible to the developer and misses hand-written impls and helpers. It can be added later without changing `version`.
- **Per-flow versions, `#[flow(version = N)]`.** Finer than the impl block, so fewer flows rejected. It is deferred to the `#[flow(..)]` options planned with v0.3.
- **No developer version at all.** It leaves no way to declare an incompatible change outside a flow, short of editing the flow.

## Rollout

1. Remove the source walk, the feature hash and source tracking from `#[flows]`.
2. Add `version = N` to `#[flows(..)]`, with tests that adding or changing it changes every step's hash.
3. Mark ADR 0004 superseded, and document `version` in the README's Upgrades section.
