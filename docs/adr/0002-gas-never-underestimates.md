# ADR 0002: Gas estimates never silently underestimate

- **Status:** Accepted; amended by [ADR 0010](0010-calls-that-come-back.md) (calls into flows, and calls that come back)
- **Date:** 2026-11-17
- **Amends:** [ADR 0001](0001-near-flow.md), sections Gas and Debug tracing (Notes)

## Context

near-flow attaches gas to every receipt a flow creates and checks the whole budget before step 0 runs (ADR 0001, Gas). The two ways to get this wrong are not equally bad:

- **Overestimating** costs the caller prepaid gas that is refunded at the end. The user can lower any figure with `exact_gas`. It only becomes a problem near the protocol's 1 Pgas prepaid gas limit, where callers, contracts in particular, run out of room to call the flow.
- **Underestimating** is a hidden bug. A resume step that runs out of gas reverts after earlier calls have committed, so its compensation never runs. Nothing in the build shows it; it surfaces in production on inputs the tests didn't use.

So near-flow must attach the least gas that still **guarantees** no receipt it creates runs out, with protocol changes (gas limits, operation costs) as the only exception.

For arbitrary Rust this can't be guaranteed outright: cost depends on data and on code the macro can't see. The invariant this ADR adopts is therefore: **no underestimate is hidden.** Every cost a flow incurs is bounded by construction, measured in a way that can't miss a path, or a compile error until the user writes a bound.

### Where underestimates hide today

Wasm gas is deterministic for a given input and state. An underestimate can only come from paths the tests didn't take, data larger than the tests used, or callee contracts.

| Gap | Today |
| --- | --- |
| A costlier path inside one receipt (an `if`/`match` arm, a `?` exit, a join of segments) that the tests never took | The profiler records each receipt's `gas_burnt`, worst observed. The untaken path is unmeasured and nothing warns. |
| A `continue` that skips an iteration's `.await` | The next iteration runs in the same receipt, up to `N` times. Profiling measures only the skips the tests made. |
| A step, finalizer or call site never reached, or changed since profiling | A compile warning, and the `near_flow::config` default (10 Tgas per resume, 8 Tgas per finalizer). |
| Reloading `self` | near-sdk deserializes the whole `STATE` value in every receipt, so its cost grows with the contract's state. |
| Continuations and call arguments | Stored, loaded and charged per byte; receipt fees assume arguments under about 50 KB. |
| Results | Decoding a result at its length cap is not in the budget, though ADR 0001 says it is. |
| Code size | Contract loading is charged per byte of Wasm, and the profiled build may be smaller than the deployed one. |
| A call's `.gas(..)` above its reserved gas; a gas setting the macro can't see; unused-gas weights other than 1 beside builder calls | Not counted, per the README. |
| Margin | A flat 20%, which is almost nothing on a small step. |

## Decision

Six changes, A to F. Each closes gaps above or keeps overestimates in check.

### A. Measure regions, compose the worst path statically

The profiler stops treating a receipt as one number. In profile builds, the macro instruments every **region** of step code it can see, with `env::used_gas()` before and after:

- each segment (the code between two `.await`s, or between an `.await` and a join);
- each arm of an `if`, `match`, or `let ... else`;
- each early exit: `?` and `return`;
- each bounded loop's head, and the path of an iteration that reaches `continue` without an `.await`.

Regions nest. The lockfile records, per region, the worst cost observed for the region's own code, excluding its child regions.

**What `used_gas()` counts** (nearcore 2.14.1, `GasCounter::used_gas`, confirmed on the sandbox). It is everything charged so far against the receipt's own attached gas: contract loading, Wasm and host-call costs, and for each promise the receipt creates, the static gas attached to it, its receipt's send *and* execution fees (about 0.89 Tgas per function call, plus 2.24 Mgas per argument byte, prepaid here for the child), and data-dependency and return-value fees. It doesn't count:

- **weight shares**, which the runtime distributes after the method returns: a receipt that attaches any call by weight always ends using all its gas, so any ratio is read before that;
- **the receipt's own execution fees**, which its creator prepaid. Its `gas_burnt` includes them, so `gas_burnt` is not what its reservation pays for.

near-flow subtracts from a region only the static gas it attached itself, never a planned weight share, which `used_gas()` never contained. Gas attached by near-sdk builder calls inside step code stays in the region's figure, which overestimates (the planner also reserves that call's gas separately) but never underestimates.

A receipt's **overhead**, its cost outside the regions, is built from parts:

- contract loading, per byte of Wasm, from the protocol's cost config; it is charged before the first region reads `used_gas()`;
- near-flow's own work in the receipt (`#[near]`'s wrapper, loading and storing the continuation, scheduling each call, writing `STATE`, returning a value) is a set of regions like the user's, and the ones that depend on size are charged by size against C's caps.

The receipt's own function-call and per-byte execution fees are not overhead: they are in its creator's region at the call site.

The planner already composes segments across `.await`s. It now composes inside receipts too: a sequence adds up, a branch takes its costliest arm, an exit counts the code before it plus the exit, and a skip path counts once per remaining iteration. A receipt's bound is its overhead plus its worst composed path.

**Self-check.** For every receipt the tests ran, the profiler composes the bound for the path that receipt took and compares it with what the receipt used from its own gas: the sum of its outcome's gas profile, plus the static gas and execution fees of each receipt it created. Both come from the execution outcome and the cost config. `gas_burnt` is the wrong figure: it includes the receipt's own execution fees and leaves out what it attached. A bound below an observation means the model is missing a cost; profiling fails and names the receipt.

So the tests no longer have to take the worst path, only to **reach every region once**. Three arms each reached once by a different test bound the step as well as a test that took the costliest one.

What stays empirical is straight-line code and what it calls: helper functions, near-sdk, and branches inside them. Each `used_gas()` call costs about 0.27 Ggas, so profile builds are slightly costlier than production, which only raises estimates.

Each region's lockfile entry is keyed by a hash of its code, like steps today (lockfile format version 3 at the time).

### B. Every gap is a compile error

These become errors in a wasm build that reads a lockfile (they were warnings, or not reported):

- a step, finalizer, call site or region with no measurement, or whose code changed since profiling;
- a call's `.gas(..)` above what near-flow reserves for it;
- a `reserve_gas`/`exact_gas` the macro can't see (not written in the awaited, forwarded or detached expression).

Each error names the region and gives two fixes: a test that reaches it, or a `reserve_gas!`/`exact_gas!` inside it, which then stands in for the measurement. Regions that diverge (`panic!`, `unreachable!`, `env::panic_str`) need neither: their receipt reverts.

An `exact_gas` is the user's to set, including below the measurement. One below the lockfile's bound for the same site gives a compile warning naming both figures, so the underestimate is stated rather than hidden.

near-flow's defaults remain only for unprofiled flows ([ADR 0007](0007-gas-settings-are-profiled.md)).

*As implemented*:
- A `.gas(..)`, `.reserve_gas(..)` or `.exact_gas(..)` written where the macro can't see it, in a helper function say, can't be a compile error: the macro sees only the flow's own code. It panics when the call is scheduled if it asks for more than the plan reserved, which reverts that step's receipt. An unseen exact setting below the plan is attached as written: it can't overspend the budget, and it is the user's explicit setting. `reserve_gas!`/`exact_gas!` statements outside a flow's code are compile errors.
- Without a lockfile, every site is a gap, as with an empty one: a native build warns, and a wasm build that isn't profiling fails.
- A step's layout hash covers its code but not where the flow sits in its file: the locations that bounded loops and `join_at_most` trace are kept in the flow's metadata, not in the step code. An edit elsewhere in the file doesn't make a step stale, now that stale steps fail the build.
- The warnings for an `exact_gas` below its measurement and for `warn_prepaid_gas_above` (D) are evaluated by the compiler on the constants as written, so a constant expression, a `reserve_gas`, or a loop bound named by a constant counts at its value.
- A receipt whose code panics before anything else can happen (a `panic!`-like statement at the top of its code, with no `return`, `?`, `break` or `.await` before it) needs no measurement; its finalizer still does.

### C. Size-dependent costs are bounded by caps

Every cost that grows with a byte count gets a cap that makes it bounded, and the budget charges the size's type's bound, or the cap when the type has none (`MaxBorshSize` for continuations, ADR 0003; `MaxJsonLen` or `MaxBorshSize` for a call's arguments and result, from its interface method's signature):

| Size | Cap | When exceeded |
| --- | --- | --- |
| A call's result | The interface method's `#[max_result_len(N)]`, else `#[flow(max_result_len = ..)]`, 16 KiB default | `Unreadable::TooLong` |
| Continuation | `#[flow(max_continuation_len = ..)]`, 16 KiB default | The flow fails |
| A call's arguments | `#[flow(max_args_len = ..)]`, 64 KiB default | The flow fails, whether the call is awaited, detached or forwarded |
| The flow's parameters | `max_args_len` | — (the entry decoded them, on the caller's gas) |
| The flow's outcome: its result, a forwarded call's, or its error | `max_result_len`; an error is cut to one trace line | The flow fails; a forwarded result is read as a failure |
| Contract state (`STATE`) | none: see below | — |

*As implemented*, every charge is a ceiling. A run-time setting can only lower it (a call's `.max_result_len(..)`), so a cap is raised only where the budget sees it: on the interface method, or in `#[flow]`. A size over its charge fails the flow where it is found: the step panics, so its changes revert and the finalizer reports the failure. A result is the exception: a longer one is `TooLong`, which the flow handles like any unreadable result.

**Oversized continuations.** A continuation over its cap can't resolve as `Reverted`: it is what the next step needs to run at all. So the macro rules the case out where it can: when every carried local's size is bounded at compile time (fixed-size types, bounded collections), the continuation's bound is checked against the cap then, and the runtime check can't fire. A local marked `#[flow(unbounded)]` ([ADR 0003](0003-bounded-carried-locals.md)) is charged at the cap, and the flow fails at the `.await` if what it carries is longer.

The cost of a size is its per-byte protocol fees and host costs, from the protocol's cost config, plus encoding and decoding. Each size is split between the receipt that sends it (encoding, sending; for a result, the callee's data-receipt fees, which the call's static gas carries) and the one that receives it (decoding), and each receipt's reservation holds its own part.

*As implemented, encoding and decoding are calibrated, not fitted per contract.* Their per-byte price `P` is, per codec, the costliest shape per byte that near-flow's sandbox tests measure on its probe contract (a JSON map of short keys, a Borsh `BTreeSet`, unit enums, arrays of one-digit numbers and the like), plus 20%: the same shape costs differently in another build of the same code, by a few tenths of a percent between machines in review. The fixed part `F` of decoding is in the receipt's profiled code. A per-contract fit of `F + P·size` from the contract's own observations, with a check that each observation lies under it, isn't implemented: the contract's tests rarely vary sizes enough to bound `P`, and the calibrated ceiling has to stand in for content costlier than any test used anyway. A shape costlier per byte than those measured (a hand-written `Serialize` or `BorshDeserialize`), or a build more than 20% slower than the probe's, is outside the guarantee.

A single per-byte ratio would overshoot badly: a 0.5 Tgas fixed cost on a 10-byte result is 0.05 Tgas per byte, about 800 Tgas at the 16 KiB cap. Decoders like Borsh and JSON are linear in their input, so the line is an upper bound at any size up to the cap.

The runtime budget check uses the bounds, except where the entry already knows a size. The types' bounds are known only to the compiler (through inference, and through autoref for interface types that may have none), so every reservation is evaluated at run time from a table the step function computes; the compile-time 1 Pgas check and `warn_prepaid_gas_above` count sizes as zero, a lower bound. Continuations and results are charged at their bounds.

*Amended:* the entry charges its parameters at their length, since it has decoded them by the time it checks, and the arguments of the calls its own receipt schedules at what they send. Before step 0 runs it checks everything but those arguments; each `.await` in its receipt, outside loops (where a later iteration may send more), checks again with its calls' arguments as built, before scheduling them. A shortfall there panics in the entry's receipt, which reverts it whole, so the flow still fails before anything commits. Charging a 4 KiB `msg` at its JSON bound, six bytes per byte, made a `ft_transfer_call` flow ask for 48 Tgas to burn 9.

**Contract state.** `STATE` can't be capped by near-flow, and it can grow between scheduling a step and running it. It is one more entry in the table of sizes: each receipt reads its length into a register (without copying it) when it plans the receipts after it, and charges loading it at that length plus a headroom, `#[flow(state_headroom = ..)]`, 25% by default, for each later receipt whose code uses `self`; every receipt is charged reading the length. A contract with large non-lazy state should move it into near-sdk's lazy collections. E reports a step that comes close to its reservation.

**near-flow's own receipts.** `__flow_note`, `__flow_reject` and `__flow_wrap` are charged their code, profiled from any test that creates them or a default otherwise, plus the longest line each is sent, by size. Their code is near-flow's, the same in every contract, so a default isn't a gap.

**Code size.** The lockfile records the size of the profiled Wasm. `cargo near-flow check-wasm <wasm>..` fails when a release build is larger, since contract loading is charged per byte. *Amended:* it also fails when the release was built by another Rust compiler than the one profiled, read from the `/rustc/<commit>/` source paths in the Wasm: a reproducible build uses its image's Rust, which can differ from the developer's.

**Calls built with near-sdk's builder.** Their arguments are already encoded inside a `Promise` near-flow can't read, so they are charged at the contract's argument cap but never checked against it.

### D. Overestimates are checked against the protocol limit

- A flow whose budget exceeds 1 Pgas still doesn't compile. With C, that check counts sizes as zero, since their bounds are known only at run time (C); sizes and `STATE` are added at run time: an entry whose runtime budget exceeds 1 Pgas fails with a message naming the state size.
- A budget above a threshold gives a compile warning, because a contract calling the flow needs room for its own receipts. The default is 500 Tgas, configurable with `#[flow(warn_prepaid_gas_above = ..)]`.

### E. Production reports steps close to their reservation

After each resume step and finalizer, near-flow compares what the receipt's own code used with what its reservation left it, past the static gas and fees of the receipts it creates. Above 90% (configurable), it reports one line:

```text
near-flow: withdraw 7f3a…: step 2 used 93% of the 1.2 Tgas reserved for its own code
```

*As implemented*: comparing with the whole reservation reports a step at its profiled worst, since the receipts it creates (a call's static gas, the next step's reservation) are most of it. A `Promise` creates its receipt only when dropped, so awaited and forwarded calls are still to come when the report is made, and detached ones, dropped at once, already charged. What a detached call charged is measured around its creation. The calls still to come are counted from the gas they are built with and their receipt fees, method name and argument bytes included; a promise near-sdk's builder built counts no static gas and no arguments. The room is also the step's whole reservation, the most over its paths and all `N` calls of a `join_at_most`, so a cheaper path or a smaller join leaves slack. Each of these makes the room larger, so the report errs toward silence, never toward a reservation that is too small.

The prefix is the debug trace's (`near-flow: <flow> <trace id>:`), so both are found by one search; without the `trace` feature, the flow id stands in for the trace id.

**When the line is written.** A resume step's usage is known only after its code has run, and a line logged there could be the one that crosses the protocol's log limits, turning the warning into the failure it exists to prevent. So it is a note (ADR 0001, Debug tracing, Notes), in production builds too: the line goes in the next resume's first line, or in a detached `__flow_note` receipt when the flow ends in that step.

Both carry the note in their arguments, which are serialized when those receipts are built, so the step can't measure after scheduling them. It reads `used_gas()` just before building them and adds bounds, all known at that point, for everything the receipt is still charged:

- each receipt's and action's send and execution fees, per argument byte and per data dependency, from the protocol's cost config, with argument sizes at C's caps;
- the host calls that build them: memory reads per argument byte and decoding each account id;
- the work after scheduling: near-sdk's `STATE` write at the state's size plus C's headroom, returning a value, and the step's remaining Wasm, as A's regions measure it.

The figure then overestimates the step's usage rather than missing what scheduling and the receipt's tail cost. It is computed in the receipt, so weight shares, distributed afterwards, are not in it.

This amends ADR 0001's Notes rule in two ways. E's notes don't depend on the `trace` feature, so a plain build creates the `__flow_note` receipt when a flow's last step is near its reservation. And the note receipt's gas is reserved on every path that ends any flow, not only flows with bounded loops.

A finalizer compares and logs directly, since all its code is near-flow's. Step 0 isn't checked: its gas is the caller's prepaid gas, which the budget check covers up front.

This is the only check that sees mainnet's data. It costs one host call per receipt and one log line only when triggered, and it catches growth (state, callee changes, inputs larger than tested) before it becomes an out-of-gas failure.

### F. The margin has a minimum

A bound is the measured worst plus the larger of `--margin` (20% default) and a fixed amount, `--min-margin` (0.25 Tgas default). A 1 Tgas step gets 0.25 Tgas of slack, not 0.2.

*As implemented*, the floor is 0.25 Tgas rather than the 1 Tgas first proposed. Each receipt is measured from its gas profile as its own code, its children's creation charged at exact fees, so the floor no longer stands in for fees. Two identical profiling runs differed by at most 0.25 Ggas per receipt, and account names from 1 to 64 bytes moved a receipt's code by up to 0.1 Tgas.

## Outside the guarantee

These remain empirical: tests plus `reserve_gas` settings, with E as the safety net. The README lists them.

- **Callee contracts.** A callee's gas is profiled against the sandbox build of it, and the mainnet callee may differ or be upgraded. A callee that runs out of gas comes back as `Reverted`, which the flow already handles, so this failure is visible.
- **Data-dependent work in user code** that is not a near-flow size: reading a stored value of variable size, iterating stored data, a loop without `.await` over a carried collection. Bounds for such loops are left for later (Rollout).
- **Branches inside functions the step calls.** The macro instruments only step code.
- **Protocol changes** to gas limits or operation costs. Profiling again after a protocol upgrade restores the bounds; the profiler fails when the sandbox's fees differ from near-flow's.
- **Codec costs** past C's calibrated ceilings, and arguments of calls built with near-sdk's builder (C).

## Consequences

- Tests must reach every region, including error exits. This is more work than today and is the point: an unreached region is an unmeasured cost. A `reserve_gas` is the explicit alternative.
- Budgets rise: caps, headroom and the floor all add gas. D keeps that visible.
- Profile builds are instrumented and differ from release builds more than today; only in the direction of higher estimates.
- The lockfile grows from one entry per receipt to one per region. It is still generated, never edited.

## Alternatives considered

- **Static worst-case analysis of the Wasm.** It would bound instruction counts without tests, but loops and host calls whose cost depends on data (storage, decoding) have no static bound without the same caps and floors, and it would have to be redone for each compiler output. A–C get the same guarantee for the code near-flow controls, with far less machinery.
- **Branch coverage instead of regions.** Requiring coverage of every branch still leaves the worst path untested; regions turn coverage into a bound.
- **Fitting a line to sizes.** A least-squares line passes below some observations. A fixed part and a per-byte part, each the worst observed, give a line above all of them.
- **The largest marginal cost between pairs of observations.** Two observations of nearly equal size whose costs differ by content give a slope of their whole difference per byte, which reproduces the blow-up at the cap.
- **The largest observed cost per byte.** Never below an observation, but small inputs give huge ratios: one 10-byte decode can make the bound at the cap hundreds of Tgas.
- **Attaching the protocol maximum.** It guarantees nothing about a single receipt's share and makes flows uncallable from other contracts.

## Open questions

- [x] Should a loop without `.await` in step code need a bound when it iterates a carried or stored collection? Not in this ADR; it stays outside the guarantee and is on the roadmap.
- [x] Should carried locals of unbounded size be an error instead of a warning? Moved to [ADR 0003](0003-bounded-carried-locals.md).
- [x] Is 25% the right default headroom for `STATE`? Yes.
- [x] What exactly does `env::used_gas()` count? Answered in A from nearcore 2.14.1 and sandbox measurements; it fixed overhead, the self-check and E.

## Rollout

1. B, D, E and F: small, and close the default-gas gap at once.
2. A: regions, lockfile format 3, and the planner composing inside receipts.
3. C: the caps, per-byte costs, `STATE` headroom and the Wasm size check.
4. Later: bounds for loops without `.await` over carried or stored collections.

*Status*: 1 and 3 are implemented. Of 2, each receipt is measured from its gas profile with its children's creation at exact fees (lockfile format 3), and near-flow's contract-wide receipts are profiled; regions inside a receipt and the self-check comparing a composed bound with each observation aren't yet.
