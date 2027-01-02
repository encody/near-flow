# ADR 0011: Versioning and releases

- **Status:** Accepted
- **Date:** 2026-12-21
- **Amends:** the versioning decision on [#39](https://github.com/encody/near-flow/issues/39) (2026-12-11), which released only `near-flow` and `near-flow-macros` together
- **Issue:** [#39](https://github.com/encody/near-flow/issues/39)

## Context

Nine crates are published. Until now they have shared one workspace version, 0.1.0. Decisions so far, on #39:

- `near-flow` and `near-flow-macros` are released together. The other crates are versioned independently.
- 0.1.0 is published by hand, in dependency order.
- release-plz comes after 0.1.0. The shared `version.workspace` is split when versions diverge.
- `near-flow`, `near-flow-ext-nep` and `near-flow-ext-mpc-signer` are published with `--target wasm32-unknown-unknown`, because near-sdk refuses a native build without one of its features.

**The crates are coupled through more than their Rust APIs.** Some couplings decide which versions work together, and the Rust APIs don't show them:

- **`near-flow` and `near-flow-macros`:** the generated code calls `near_flow::__private`, so the root manifest pins the macros with `=`.
- **`flow-gas.lock`:** the installed `cargo near-flow` writes it through its own copy of `near-flow-profile`. The contract's build reads it through the `near-flow-profile` that `near-flow-macros` resolves. The format version must match exactly (`near_flow_profile::VERSION`), or the build stops.
- **Profiling's records:** a profiling build of `near-flow` writes tag lines, the sandbox runner in `near-flow-profile` collects them, and `cargo near-flow` reads the result.
- **`near-flow-gas`:** the macro plans budgets with it, the runtime charges with it, and the profiler checks it against the network's fees.
- **`borsh-bounded` and `borsh-bounded-derive`:** the derive is pinned with `=`.
- **The extension crates:** `near-flow-ext-nep` and `near-flow-ext-mpc-signer` depend on `near-flow` and nothing else of ours. The MPC signer's interface follows its own contract, not a NEP, and its README already says it is versioned on its own.

**A version can't promise compatibility on chain.** The schema hash covers the contract's whole `Cargo.lock` (ADR 0004). Any change to near-flow, a patch included, makes a deploy reject the continuations of the old code. Upgrading near-flow therefore always means draining in-flight flows (docs/upgrades.md) and profiling again: the code size and gas move. Semver here can only cover the Rust API and which crates work together.

**What the tools can do:**

- **release-plz** opens a release PR with the version bumps and changelogs, and publishes when it is merged.
  - `version_group` gives a set of packages one version.
  - It has no setting to pass `--target` to `cargo publish`, but it has `publish_features`, the features used for the verification build.
  - It runs cargo-semver-checks on libraries.
  - It reads conventional commits (`feat:`, `fix:`, `!`) to choose the bump and group the changelog (with git-cliff). This repository's commits haven't used them.
- **The repository merges by squash only**, with the PR's title as the commit's title. A PR's title is the commit on `main`.
- **crates.io trusted publishing:** a GitHub workflow gets a short-lived token through OIDC (`id-token: write`), so no token is stored. release-plz supports it. A crate's first version can't be published this way: crates.io requires a manual first publish.
- **cargo** (since 1.90) publishes several packages in one `cargo publish`, in dependency order, waiting for each to reach the index.
  - A dry run resolves the packages that aren't published yet against each other.
  - **Checked on 2026-12-21:** `cargo publish --dry-run --features near-flow/tester` with all nine crates passes natively. `tester` turns on near-sdk's `unit-testing` for the verification build only. The published manifests are unchanged.

## Decision

**Three release units.** Crates in a unit always have the same version, as a release-plz `version_group`:

| Unit | Crates | Why together |
|---|---|---|
| near-flow | `near-flow`, `near-flow-macros`, `near-flow-gas`, `near-flow-profile`, `cargo-near-flow` | Generated code, the lockfile, profiling's records and the cost model pass between them |
| borsh-bounded | `borsh-bounded`, `borsh-bounded-derive` | The derive is pinned with `=` |
| each extension | `near-flow-ext-nep`, `near-flow-ext-mpc-signer`, one unit each | They follow their interfaces ([README](../../README.md#crates)) and depend only on `near-flow`'s API |

This replaces the earlier plan to version `near-flow-profile` and `cargo-near-flow` independently. Users need one rule: install the `cargo-near-flow` whose version matches their `near-flow`.

**Semver, while 0.x:** a minor release (0.1 → 0.2) for anything that breaks a user, a patch release for anything else. Breaking means any of these:

- the Rust API, as cargo-semver-checks reports it;
- the `flow-gas.lock` format (`near_flow_profile::VERSION`), or profiling's records;
- a higher minimum Rust (`rust-version`);
- a new minor version of `near-flow`, for the extensions: their APIs carry `near-flow`'s types, so a contract mixing an extension built on 0.2 with `near-flow` 0.1 has two `near-flow`s and doesn't build.

A patch can still change code size, gas and schema hashes, as any upgrade does. The changelog says when a release changes the cost model.

**Conventional commits, in PR titles.** Every PR title, and so every commit on `main`, is `type(scope): summary`:

- **Types:** `feat` (a new capability), `fix`, `perf` (less gas or a smaller Wasm), `docs`, `refactor`, `test`, `ci`, `build` (manifests, dependencies, toolchain), `chore`. `.github/workflows/pr-title.yml` holds the list CI enforces; the changelog's parsers must match it.
- **Scope**, optional: the crate without its `near-flow-` prefix (`macros`, `profile`, `gas`, `cargo-near-flow`, `borsh-bounded`, `ext-nep`, `ext-mpc-signer`), or `adr`. Leave it out for `near-flow` itself or a change across crates.
- **`!` marks a breaking change** (`feat(profile)!: …`), for any break listed under Semver above. The PR's description says what users must do.
- **CI checks the title** of every PR against this form, so a squash merge can't bring in another.

release-plz bumps a release unit's minor version for a `!`, and its patch version for anything else, `feat` included (`features_always_increment_minor = false`, while 0.x). cargo-semver-checks catches an API break whose title lacks the `!`. The changelog lists `feat`, `fix`, `perf` and `docs` commits under their types, breaking changes first, and leaves out the rest. Whoever reviews the release PR can still set a version by hand with `release-plz set-version <crate>@<version>`, for every crate in the unit. That's how an extension gets its minor bump when `near-flow`'s moves: release-plz would give it a patch, since none of its own commits carry a `!`.

This applies from this ADR on. The history before it isn't rewritten: 0.1.0's changelog is "first release".

**Automation, after 0.1.0:**

- `.github/workflows/release-plz.yml` runs on every push to `main`. It has two jobs:
  - **`release-pr`** opens or updates the release PR: version bumps, dependency requirements and each crate's `CHANGELOG.md`. It runs in a concurrency group without cancelling, so two pushes don't race on the release PR.
  - **`release`** publishes the crates whose versions aren't on crates.io yet. It tags each one `<crate>-v<version>` and creates a GitHub release.
- **Only merging the release PR publishes.** The release PR is a normal PR: CI runs on it, and merging it is the approval. GitHub runs no workflows on a PR opened with the workflow's own `GITHUB_TOKEN`, so `release-pr` opens it with a GitHub App's token instead; the App can write contents and pull requests, and nothing else.
  - `release_always = false`.
  - The `release` job runs in a GitHub environment named `release`. The crates' trusted-publisher settings name that environment, so no other job can get a publishing token.
- **Verification builds:** `publish_features` is `["tester"]` for `near-flow` and `["near-flow/tester"]` for the two extensions. CI's "Package the published crates" step keeps checking that they build for wasm32.
- **Versions:** `version.workspace = true` is split into a version in each crate's manifest. The inter-crate requirements stay in the root `[workspace.dependencies]`, and release-plz updates them. The `=` pins stay.
- **New crates:** a crate's first version is published by hand (crates.io's rule); release-plz takes over from the second.

**0.1.0, by hand:**

1. Merge everything for the release, with CI green.
2. On a clean checkout of that commit, run one command: `cargo publish --features near-flow/tester` followed by `-p` for each of the nine crates. cargo orders them by dependency.
3. Tag the commit `<crate>-v0.1.0` for each crate.
4. Update the root README's install section from `git` dependencies to crates.io.
5. On crates.io, add the repository as a trusted publisher for each crate: workflow `release-plz.yml`, environment `release`. Then add release-plz (#39).

## Consequences

- **One version to know.** The lockfile's format moves only in a minor release of all of them together.
- **Unchanged crates get releases.** A fix to `cargo-near-flow` alone also releases `near-flow` with no changes. Users can skip it, but `cargo update` brings it in, and with it a drain and a new profile, since the schema hash covers `Cargo.lock`. The changelog should say when a release changes nothing on chain.
- **Format and minimum-Rust breaks rely on review.** cargo-semver-checks backs up a missing `!` only for API breaks.
- **No publishing token is stored.** Publishing needs a merged release PR and the `release` environment. The one stored secret is the GitHub App's key, which can open the release PR but can't publish.
- **Follow-ups:**
  - `cargo near-flow` should name the version to install when a lockfile's format is newer or older than its own. Today it says to regenerate the lockfile, which can't help when the installed tool is the older one.
  - Before the first release PR, run `release-plz update` locally, which edits the manifests and changelogs without opening a PR. It checks the version groups and the split versions. It should also check how `set-version` treats a version group, which release-plz's docs don't say. Done; see the notes below.

## Notes from setting it up (2027-01-02)

release-plz 0.5.1, checked locally with `release-plz update` and a `fix(borsh-bounded):` commit:

- **The version groups work:** `borsh-bounded` and `borsh-bounded-derive` moved together, and so did the near-flow unit.
- **`set-version` changes only the crates it names.** To move a unit, name every crate in it: `release-plz set-version near-flow@0.2.0 near-flow-macros@0.2.0 near-flow-gas@0.2.0 near-flow-profile@0.2.0 cargo-near-flow@0.2.0`. It also renames the changelog's newest entry, so run it on the release PR's branch, where that entry is the new release's.
- **The first release after the setup releases all nine crates.** release-plz compares each crate with its published copy, including the original `Cargo.toml`, and splitting `version.workspace` changed all nine manifests. So the first release PR bumps every crate to 0.1.1. The crates without changes of their own get an empty changelog entry: write one in the release PR, for example "No changes of its own".
- **A release can carry its dependents along.** The changelog's `Dependencies` group lists them. release-plz says "updated the following local packages" when a crate is released only because another of ours was.
- **cargo-semver-checks can't use a dependency's feature,** such as `near-sdk/unit-testing` or `near-flow/tester`, and without one near-sdk won't build natively. So the crates that depend on near-sdk have a feature of their own, `__native`, which turns on near-sdk's `non-contract-usage` (#123). cargo-semver-checks builds the published baseline with the same features, so it could use `__native` only from 0.1.1, the first version that has it (#126).
- **`release-plz release --dry-run` can't check a release of several crates.** It checks each crate alone against crates.io, where the new versions of its dependencies aren't published yet. Each crate's own verification build does pass alone with its `publish_features`, at the published versions: `cargo publish --dry-run -p <crate>`.

## Alternatives

- **Every crate independent, with a compatibility table.** Smaller releases, but `cargo-near-flow` would have to read the user's `near-flow-profile` version and know which formats each version speaks. Lockstep gets that for free.
- **One version for all nine crates.** Simplest, but `borsh-bounded` is meant to be used without near-flow, and its version shouldn't move with near-flow's. The extensions follow interfaces that change on their own schedule.
- **The repository's earlier titles, without types.** They read well as changelog entries, but release-plz couldn't tell a breaking change from a fix. Every format break would have relied on whoever reviews the release PR remembering it, and the changelog would be one ungrouped list.
- **A stored crates.io token.** It works from the first release, but it is a long-lived secret.
- **Publishing on every push to `main` (`release_always = true`).** Fewer steps, but a version bump merged by mistake would publish at once.
