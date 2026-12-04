# ADR 0004: The schema hash covers the contract's whole source

- **Status:** Superseded by [ADR 0005](0005-flow-compatibility-is-declared.md)
- **Date:** 2026-11-18
- **Amends:** [ADR 0001](0001-near-flow.md), section Upgrades (strict detection)

## Context

A continuation may resume only the code that created it (ADR 0001, Upgrades). Its `SCHEMA_HASH` covers the flow's signature and body and the step's number; ADR 0003 adds the `#[flows(..)]` arguments and near-flow's `FORMAT_VERSION`.

That still misses code the flow depends on but doesn't contain. The commonest case is a carried type defined elsewhere:

```rust
// src/orders.rs
#[derive(BorshSerialize, BorshDeserialize, MaxBorshSize)]
pub struct Order { pub id: u64, pub amount: u128 }   // an upgrade adds `pub fee: u128`
```

A flow carrying an `Order` across an `.await` hashes the same before and after the upgrade, so a continuation written by the old code is decoded as the new type. That panics, or worse, decodes into wrong values and runs on them. The same goes for a helper function the flow calls, a constant it reads, a dependency's version, or a `BorshSerialize` impl written by hand.

The rule from ADR 0001 is that a code change is never assumed compatible. Deciding which changes outside a flow can affect it would need exactly the judgement that rule avoids.

The hash is a backstop, not the upgrade mechanism: draining before a deploy is (ADR 0001, Upgrades). It decides what happens when a continuation meets other code anyway: a deploy that skipped the drain, a flow that outlasted it (a stuck flow ages out of `is_complete` but its receipt may still run), or v0.3's long waits. Without it, new code runs on old bytes and may commit state from wrong values; with it, the resume fails and the finalizer releases the flow's locks. Because it only matters when a drain was bypassed, a best-effort hash is enough.

## Prior art

- **Durable execution pins runs to a whole build, not a function.** Temporal's worker versioning routes each workflow run to workers with the build ID it started on, and recommends a git commit SHA as that ID ([Temporal versioning](https://mintlify.com/temporalio/temporal/advanced/versioning)). ADR 0001 already follows this family. Its identity is the build, which is what this ADR adopts.
- **Hand-bumped versions are the common fallback, with tooling to catch mistakes.** Substrate bumps `spec_version` per runtime upgrade and keeps a `StorageVersion` per pallet, checked by `VersionedMigration`; a forgotten bump is a known failure mode ([Substrate upgrades](https://docs.substrate.io/main-docs/build/upgrade), [frame-support migrations](https://docs.rs/frame-support/45.0.0/src/frame_support/migrations.rs.html)). ADR 0003's `FORMAT_VERSION` is such a version, guarded by a golden test; contract code gets no hand-kept version.
- **Type-structure hashes** detect changed message types between versions of a crate: `type-signature`, `type_hash` and `tysh` derive one, and `abi_stable` checks `TypeLayout` when a library loads ([type-signature](https://docs.rs/crate/type-signature/0.1.2), [type_hash](https://docs.rs/crate/type_hash/0.3.0), [tysh](https://docs.rs/crate/tysh/0.1.0/source/README.md), [abi_stable](https://docs.rs/abi_stable)). They see only structure: a changed hand-written impl or helper passes (Alternatives).
- **NEAR identifies deployed code by its Wasm hash.** cargo-near's reproducible builds and NEP-330's `contract_source_metadata` let anyone rebuild a contract and compare hashes ([reproducible builds](https://docs.near.org/sdk/rust/building/reproducible-builds), [NEP-330](https://nomicon-pr-504.onrender.com/Standards/SourceMetadata)). That identity lives outside the contract: it can't read its own code hash.
- **Proc macros that read files** make Cargo track them with a dummy `include_str!`/`include_bytes!` constant, as `pest_derive` documents for grammar files ([pest_derive](https://docs.rs/crate/pest_derive/1.0.6/source/src/lib.rs), [pre-RFC](https://internals.rust-lang.org/t/pre-rfc-add-a-builtin-macro-to-indicate-build-dependency-to-file/9242)). The direct API, `proc_macro::tracked::path`, is still unstable ([#99515](https://doc.rust-lang.org/unstable-book/library-features/proc-macro-tracked-path.html)).
- **Cargo itself** decides freshness by mtime, with content checksums behind the unstable `checksum-freshness` ([fingerprint docs](https://doc.rust-lang.org/nightly/nightly-rustc/cargo/core/compiler/fingerprint/index.html)). Its fingerprints aren't exposed to macros, so near-flow hashes contents itself.

## Decision

**`SCHEMA_HASH` includes a hash of the contract crate's whole source.** Any change to it rejects every continuation written before, with the "started by other code" error.

The hash is **best-effort**: it covers the source as Cargo's files lay it out, found without parsing any Rust. Code that reaches the build some other way (below) is missed, which takes deliberate effort to arrange and isn't worth parsing every file to catch.

### What is hashed

The `#[flows]` macro reads, from the crate being compiled (`CARGO_MANIFEST_DIR`):

- every `.rs` file under `src/`, skipping hidden files and directories, and `build.rs` if present;
- `Cargo.toml` and `flow-gas.lock`;
- the workspace root's `Cargo.toml`, whose profiles change behaviour (`overflow-checks` decides whether arithmetic panics or wraps) and whose `[patch]` sections redirect dependencies;
- `.cargo/config.toml`, or the legacy `.cargo/config` (which Cargo reads instead when both exist), in the package and in each directory above it up to the workspace root, which can also set profiles, `[patch]` and `rustflags`. It is named explicitly, so the rule that skips hidden directories doesn't apply;
- the whole `Cargo.lock` that the build uses, the workspace root's (Cargo ignores a member's own), which pins every registry and git dependency by version, checksum or commit. A workspace shares one lockfile, so a dependency change in any member, a test crate's included, changes the hash; trimming it to the contract's own dependency graph would mean parsing and walking the lockfile, for no more than fewer needless rejections at a deploy that drains anyway;
- for each path dependency, and each `[patch]` that points to a path, found through the manifests above, the same files: `.rs` sources under its `src/`, `build.rs` and `Cargo.toml`, recursively. `Cargo.lock` doesn't checksum path dependencies, so their sources are read directly.

It also hashes which of the crate's own features are enabled. Features are passed on the command line, not in files, so the generated code combines the macro's hash with one `cfg!(feature = "..")` per feature declared in `Cargo.toml`, in a `const` expression.

Files are hashed as bytes, sorted by path. A changed comment changes the hash: that is the cost of not judging which changes matter.

### Reproducibility

The hash is compiled into the Wasm, so a reproducible build (cargo-near's, verified through NEP-330) only reproduces if the hash depends on nothing but the build's committed inputs. Two checkouts of the same commit must hash the same. Three rules ensure it:

- **Only files the build can read are hashed**: `.rs` sources and the named manifests, not editor backups, `.DS_Store` or other clutter. An untracked `.rs` file in a developer's `src/` still counts; a verified deploy is built from the committed snapshot, which doesn't have it.
- **Line endings are normalized** to LF before hashing, since git's `autocrlf` checks the same commit out differently per platform. This is the only normalization.
- **Paths are relative and use `/`**: each file is named, and ordered, by its path relative to the workspace root, so where and on which OS the repository is checked out doesn't matter, even for a path dependency outside the root.
- **The workspace root is Cargo's**: `package.workspace` when set, else the nearest `[workspace]` above unless it excludes the package. Each path dependency's `workspace = true` dependencies resolve in its own workspace.
- **Tokens hashed canonically**: a flow's code and its `#[flows(..)]` arguments are hashed as their tokens, not as `TokenStream`'s printed form, whose spacing may change between toolchains.

A test in near-flow's CI builds the example contract from two copies of the repository, at different absolute paths, one with CRLF line endings and one with an untracked editor backup (`src/lib.rs~`) and `.DS_Store` in `src/`, and asserts the two `SCHEMA_HASH`es are equal.

Each flow's `SCHEMA_HASH` is then the hash of the crate hash, the `#[flows(..)]` arguments, `FORMAT_VERSION`, the flow's signature and body, and the step's number. The flow-level parts are already inside the crate hash; they stay so that flows and steps keep distinct hashes.

### Rebuilding when a file changes

A proc macro that reads files doesn't tell Cargo about them, so a change to `orders.rs` alone would not re-run `#[flows]` and the hash would go stale. The macro emits, for every file it read,

```rust
const _: &[u8] = include_bytes!("/abs/path/to/src/orders.rs");
```

which makes Cargo track the file. An unused `const` is not emitted into the Wasm, so this costs nothing in the contract. (`proc_macro::tracked_path` would do this directly once it is stable.)

Cargo can only track files the macro already read. Adding a `.rs` file that no `mod` refers to, or deleting one, therefore leaves an incremental build with the old hash while a clean build gets a new one. That can't miss a code change: a file only becomes code through a `mod` line in a file that is already tracked, and editing that file re-runs the macro, which then reads the new one. So the difference is limited to files that aren't part of the build, and release builds should be clean, as cargo-near's reproducible builds are.

### What is not hashed

- **The toolchain.** As ADR 0001 decided, a compiler upgrade alone rejects nothing: Borsh encodings don't depend on it.
- **Files outside the source closure**: tests, examples, benches, documentation. They don't reach the contract's Wasm. Their dependencies do reach the shared `Cargo.lock`, which is hashed whole.
- **The contract's Cargo version.** Most contracts don't bump it between deploys, and when it does change it says nothing the sources don't.

### What it misses

- **Files pulled in from outside the hashed directories** by `#[path = ".."]` modules, `include!`, `include_str!` or `include_bytes!`. Finding them would mean parsing every source file.
- **Sources generated into `OUT_DIR`** are not read, but they come from `build.rs` and its inputs, which are hashed when they are inside the package.
- **Build settings from the command line or environment**: dependency features (`--features near-sdk/..`), `RUSTFLAGS` and `CARGO_PROFILE_*` variables. Only the crate's own features are hashed.
- **Per-machine Cargo config**: `$CARGO_HOME/config.toml` and config files above the workspace root. Hashing them would make the hash differ between machines building the same commit.

### The gas lockfile keeps its own keys

`flow-gas.lock` is hashed into `SCHEMA_HASH`, and its entries are keyed by each step's `layout_hash`, which covers only that step's own code. Writing the lockfile therefore doesn't change the keys it was written under. Keying entries by `SCHEMA_HASH` instead would make every profiling run change the keys it writes, so profiling would never settle.

## Consequences

- Any deploy with changed code rejects every flow in flight, not only flows whose code changed. This is no extra burden for the documented upgrade procedure, since drains already cover the whole contract, but an undrained deploy now fails every flow in flight, where it used to fail only changed flows.
- A deploy whose sources are identical, rebuilt on another machine, rejects nothing, even if the Wasm differs.
- v0.3's long waits (`flow::signal`, `#[flow(stored)]`) can outlast a drain. With this ADR, any deploy would reject them, so their versioning, already left to v0.3, must account for it.
- Builds read the source closure once per `#[flows]` impl block. For a contract this is a few files and is cheap next to compiling them.

## Alternatives considered

- **Hash only the flow's code (ADR 0001).** Misses carried types and everything else defined outside the flow.
- **A layout hash from `#[derive(MaxBorshSize)]`.** Precise: only changes to carried types would reject flows. It misses hand-written `BorshSerialize` impls whose logic changes while their fields don't, helper functions, constants and dependencies.
- **A git commit SHA** (as `vergen` or `built` embed, and Temporal recommends for build IDs). It changes with every commit, including ones that touch nothing the contract builds from, misses uncommitted changes, and isn't available outside a checkout, such as from a source archive.
- **Git tree hashes** for the crate and its path dependencies. They would handle untracked files, line endings and paths for free, but still need a dirty-tree fallback, a fallback when there's no checkout, and either a `git` binary or a git library in the proc macro. The file walk with three reproducibility rules is simpler.
- **The contract's Cargo version.** Not bumped reliably, so it misses most of what it would be for.
- **The deployed Wasm's hash.** Complete, but a contract can't read its own code hash, so it would need a post-build step that patches the hash into the Wasm. It would also make a compiler upgrade, or a non-reproducible rebuild, reject flows.
- **Parsing the sources to follow `#[path]` modules and `include!`s.** Complete where this ADR is best-effort, at the cost of a Rust parser and a parse of every file on every build, to catch layouts that mostly arise from deliberately working around the hash.
- **Normalizing sources (token streams, no comments).** Fewer spurious rejections, but it makes the hash depend on a parser of every file and still treats formatting-only changes as a question of judgement.

## Open questions

- [x] Should files outside the hashed directories be found? No: the hash is best-effort, and finding `#[path]` modules or `include!`d files would mean parsing every source file. Path dependencies are still followed, since that needs only their `Cargo.toml`.
- [x] What about generated or vendored sources? Generated sources follow from the hashed `build.rs`; vendored registry dependencies are pinned by `Cargo.lock`'s checksums.

## Rollout

1. The source-closure walk, the feature hash and the `include_bytes!` tracking in `#[flows]`.
2. `SCHEMA_HASH` combines them with ADR 0003's parts.
3. A test that changing a file outside the flow, such as a carried type, makes a continuation from the old build fail with "started by other code".
4. The two-checkout reproducibility test.
