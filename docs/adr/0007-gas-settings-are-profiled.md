# ADR 0007: Gas settings are recorded by profiling, and a flow can opt out of profiling

- **Status:** Accepted; amended by [ADR 0008](0008-a-receipt-runs-one-flow.md) (one flow per receipt), [ADR 0009](0009-no-locks.md) (no locks) and [ADR 0010](0010-calls-that-come-back.md) (calls into flows, and calls that come back)
- **Date:** 2026-12-05
- **Amends:** [ADR 0002](0002-gas-never-underestimates.md), section B (gas settings standing in for measurements, and `#[flow(gas = "manual")]`) and section D (`warn_budget_above`, its value and name); [ADR 0001](0001-near-flow.md), the `.gas(..)` setter; [ADR 0005](0005-flow-compatibility-is-declared.md), the arguments in schema hash

## Context

ADR 0002 B lets a gas setting stand in for a measurement. The `#[flow]` macro reads the settings from the flow's code: `.gas(..)`, `.reserve_gas(..)` and `.exact_gas(..)` on an awaited, forwarded or detached expression, and `reserve_gas!`/`exact_gas!` statements. It adds them to the plan. For that to work, a setting must be a constant written where the macro can see it. `reserve_gas!` must be a top-level statement in the flow, and a call's setting must be written in the awaited expression itself.

Those rules turned out to be the costly part:

- **Settings that depend on data can't be written.** A per-item floor in a join, `ks.map(|k| svc.get(k).reserve_gas(f(k)))`a floor from state, `reserve_gas!(Gas::from_tgas(self.n))`, and a setting inside an `if` or a helper are all compile errors. These are the cases where profiling is most likely to miss the worst case, so they are the ones that most need a setting.
- **The plan has two sources.** The parser, the planner and the gap rules each have to agree on which method names count as settings, how `.gas(..)`, floors and exact settings combine, and which settings close a gap. Four of the review findings on #20 were cases where they disagreed.

`#[flow(gas = "manual")]` builds on the same parsing. With no lockfile, a flow's budget is `near_flow::config`'s defaults plus every setting the macro read. That is right only while every call carries a constant setting in its awaited expression.

### Who sets gas by hand

Automatic profiling should cover nearly every flow. Setting gas by hand serves three different needs:

1. **The profiler is right in general but wrong at one point.** The callee in production isn't the one the tests ran against: a mock (`mock-ft`), an older version, or a third party that has since upgraded. Some callees state a requirement rather than a cost: NEP-141's `ft_transfer_call` needs enough gas for the receiver's callback. Production state can outgrow test state, a protocol upgrade can change fees, and the profiler itself can have a bug. Almost all of these are about **calls**, not the flow's own code, which profiling measures well.
2. **There is no profiler.** The contract has no sandbox tests yet, it is a prototype, or the developer's machine can't run the profiler comfortably. A flow that tests don't reach at all belongs here too.
3. **Full control over every receipt.** This is a hand-written contract's model, the opposite of what near-flow is for.

The first need is a correction at one call or step, inside a profiled flow. The second needs no correction, because there are no measurements: it needs a way to run a flow without them. The old manual mode tried to serve both with one per-call mechanism, which is why it needed the macro to parse settings.

## Decision

### A. Settings are runtime values that profiling records

`.reserve_gas(..)`, `.exact_gas(..)`, `reserve_gas!` and `exact_gas!` take any expression and may be written anywhere a step's code runs, helpers included. The macro no longer reads them. `Call`'s `.gas(..)` (ADR 0001) is removed: it set a floor exactly as `.reserve_gas(..)` does.

- **Profiling records them.** In a profile build, each receipt logs what it asked for (its `reserve_gas!`s and `exact_gas!`s) and what each call it created asked for, beside the gas it used. A bound is the larger of the worst usage plus margin (ADR 0002 F) and the largest setting observed, or exactly an `exact_gas` when every observation of the item had one: a run without it, on a path where it isn't written, keeps its usage in the bound. The lockfile is the plan's only source. A call built with near-sdk's builder is the exception: its `Promise` hides the static gas it was built with, so only its usage is recorded and production can't check it.
- **Production checks them against the plan.** A call whose setting asks for more than its flow reserved for it panics when it is scheduled, which reverts the step and names the call. This happens when no profiled test made the call with a setting that large. A detached call may ask for up to the largest plan of any call its step detaches, since branches and loops change which detached call comes when.
- **Unprofiled bounds are not checked.** A call with no bound, never profiled, is built with its own settings. That is what `FlowTester` unit tests and the first profiling run see. *Amended:* "no bound" was first written as a bound of 0, so an `exact_gas` of 0 read as never profiled (and a logged setting of 0 as none). Absence is now explicit: the lockfile writes a call no test reached as `"unprofiled"` (format version 4), and the log lists an exact setting of 0. 0 is a bound like any other.
- **Profile builds observe, never enforce.** A setting larger than the bound it is about to replace would otherwise fail the run meant to record it.
- **A setting that grows can need a second pass.** The budget comes only from the lockfile, so the first run after a setting grows can fail a test that runs a flow at exactly its budget. `cargo near-flow profile` keeps what failed tests observed and runs again. A failed run may stop before an item's worst path, so what it observed only raises bounds.
- **An `exact_gas` below what was used** is reported by profiling, against the raw usage, instead of by a compile warning. *Amended:* it is a warning in `--check` too, not a failure. The item drew on its weight share of unused gas, which a transaction attaching exactly the budget doesn't leave; but exact means "whatever was profiled", and profiling again can't change it. It is how a call says its gas is the caller's to attach: `.exact_gas(Gas::from_gas(0))` with the default weight gives a NEP-141 receiver whatever the caller attached beyond the flow's budget, as `ft_transfer_call` does by convention, instead of a bound from whichever receivers the tests used.
- **`--check` covers settings too.** It fails on a setting above its item's bound, which would panic in production, on an `exact_gas` the bound no longer equals, and on a `reserve_gas` below the gas used, which has no effect.
- **One rule combines settings, on calls and steps alike.** `reserve_gas` settings add up as a floor, so each helper a step calls can declare its own part. `exact_gas` wins over every floor, whatever the order. Of two, the last wins. (A call's last setting used to win and a step's settings all added up; neither was what a reader of the code would guess, and they disagreed.)
- **An interface can declare a call's floor.** `#[reserve_gas(<Gas>)]` on an `ext` trait method starts each of its calls with that `.reserve_gas(..)`, so it follows the rule above like any call's floor. It is for a callee that refuses less gas than it uses (the MPC signer's `sign` refuses less than 15 Tgas, but yields before using it), which profiling can't see because it measures use. Methods without one are unchanged.
- **An interface can declare a call's exact setting** (amended), `#[exact_gas(<Gas>)]`, for a callee its caller chooses at run time, such as NEP-141's `ft_on_transfer`: profiling measures only the tests' callee, so its figure is a property of the test fixture, not of the call. near-flow-standards' receiver hooks declare 0, the NEP-141 convention that the caller supplies the receiver's gas, which the call gets as its weight share of unused gas. This was first ruled out, since an exact figure for every caller defeats profiling; for a caller-chosen callee there is nothing to profile. Like the floor, and unlike the rejected `#[gas(..)]` below, it is a run-time setting, not a planning constant the macro reads.
- **Named for what they do.** The settings were first named `.gas_hint(..)` and `.gas_override(..)` (and `gas_hint!`, `gas_override!`). "Hint" reads as an estimate, but the setting is a floor that production enforces, and floors that add up are reservations, so they are now `reserve_gas` and `exact_gas`: "reserve at least this, more if profiling measured more" and "exactly this".
- **A setting is only accepted where it can act.** `.reserve_gas(..)` and `.exact_gas(..)` exist only on calls started with `ext_awaitable`; a call built with near-sdk's builder has its gas set there. Written in an unprofiled flow's body (D), `reserve_gas!` and `exact_gas!` are a compile error. A helper may still contain them: in an unprofiled flow's step, and outside flow code, they do nothing. (Panicking outside flow code was tried and dropped: a plain method two flows share, as ADR 0008 recommends, may also be called by a transaction.)

### B. A gap is closed by a test, or by opting out

ADR 0002 B's two fixes for a gap were a test that reaches it or a setting inside it. Only the test remains. A setting a test never reaches is never recorded, so it can't stand in for a measurement. A gap still fails the wasm build, and its message now offers a test or `#[flow(unprofiled)]` (D).

### C. How much control, and where

| Level | What the user writes | For |
| --- | --- | --- |
| 0. Automatic | nothing | nearly every flow |
| 1. Per call | `.reserve_gas(..)` (a floor), `.exact_gas(..)` (exact); an interface method's `#[reserve_gas(..)]` | need 1: callees, profiler bugs |
| 2. Per step | `reserve_gas!`, `exact_gas!` | need 1, rarer: the flow's own code |
| 3. Per flow | `#[flow(unprofiled)]`, `#[flow(unprofiled, min_prepaid_gas = <Gas>)]` | need 2 |
| 3. Per impl block | `#[near_flow::flow(unprofiled)]` on the impl block | need 2, for a whole contract |
| 4. None | a plain `#[near]` method with near-sdk promises | need 3 |

Levels 1 and 2 work through profiling (A). Level 1 also works in unprofiled flows, where a call's setting is simply its static gas.

### D. Unprofiled flows

`#[flow(unprofiled)]` on a flow, or `#[near_flow::flow(unprofiled)]` on the impl block for every flow in it, plans the flow without lockfile bounds. The two are one flag, spelled the same way: the impl block's is a default for its flows. (The impl block's attribute was named `#[flows]` until the two were given one name.)

- **Every receipt gets `near_flow::config`'s defaults.** That covers the entry, each resume step, each finalizer, `__flow_reject`, `__flow_wrap` and `__flow_note`.
- **Calls get what their own settings ask for**, unchecked, and share unused gas by their NEP-264 weight (1 by default), as near-sdk calls do.
- **Resume receipts share unused gas too** (`config::UNPROFILED_RESUME_WEIGHT`, 1). A profiled resume step's static gas covers the rest of its path, so it takes no share (`config::RESUME_WEIGHT`, 0). An unprofiled one's covers only the defaults, so it shares the leftover with the calls, as a hand-written callback does.
- **Finalizers, `__flow_reject` and `__flow_note` keep fixed reservations and no weight.** They are near-flow's own small code, and they are what releases locks and reports failure.
- **The entry checks for the defaults' path, a minimum.** `min_prepaid_gas = <Gas>` raises it: the entry rejects a transaction with less prepaid gas than that, before anything happens. It is a floor the flow may spend past, not a cap: resume steps and calls share whatever more the caller attaches. It never lowers the computed budget, and it counts toward `warn_prepaid_gas_above` (ADR 0002 D). It is only for unprofiled flows: a profiled flow needs what its lockfile measured.
- **Nothing is profiled.** An unprofiled flow logs no profiling tags, so `cargo near-flow profile` writes no bounds for it and `--check` doesn't fail on it. A contract whose flows are all unprofiled needs no `flow-gas.lock`.
- **`reserve_gas!` and `exact_gas!` have no effect** in an unprofiled flow. Nothing records them, and a resume receipt's reservation is fixed by the receipt before it, before the step's code runs. Written in the flow's own body, they are a compile error (A).
- **Production reports (ADR 0002 E) compare against the receipt's actual gas**, its reservation plus its share, since that is what it can run out of.

`#[flow(gas = "manual")]` is removed. Using it is a compile error that names its replacement.

**What an unprofiled flow keeps, and what it gives up.** Finalizers always run, so locks are always released and a failed flow is always reported to its caller. A resume step, though, can run out of gas. Its changes revert after the calls before it committed, so compensation written in that step doesn't run. That is the failure ADR 0002 exists to prevent. Its invariant, "no underestimate is hidden", still holds because the opt-out is written on the flow: an unprofiled flow states the risk instead of hiding it. The flow behaves as a hand-written contract would.

### E. Full control is plain near-sdk

near-flow doesn't offer per-receipt control. A contract that needs it writes those methods without `async`, in a `#[near]` impl block with or without `#[flow]`. An `ext` interface's `Call` converts into a near-sdk `Promise`, so hand-written chains can still use the typed interfaces. Drains (ADR 0001, Upgrades) don't affect plain methods.

### F. Gas options are not in the schema hash

How a flow's gas is planned changes nothing a continuation resumes: a continuation carries its own reservation. Like `warn_prepaid_gas_above` and `report_gas_above_percent`, the impl block's `unprofiled` is left out of schema hash (ADR 0005), and so is a flow's own `#[flow(..)]`. Switching a flow between profiled and unprofiled rejects nothing in flight.

### G. Gas arguments are `Gas` expressions

`min_prepaid_gas` and `#[flow(warn_prepaid_gas_above = ..)]` take an expression of type `Gas`, which the compiler evaluates: `Gas::from_tgas(200)`, `Gas::from_ggas(200_500)` for a fraction of a Tgas, or a named constant shared with tests. The macro passes the expression into the flow's constants, so it needs no parser of its own. A bare number, which would leave its unit unsaid, is a compile error that shows the `Gas::from_tgas(..)` form. This replaces ADR 0002 D's `warn_budget_above = <Tgas>`.

The name `min_prepaid_gas` uses NEAR's own term for the gas a transaction attaches, and says it is a floor. `budget` alone could be read as a NEAR amount or as a cap.

### H. Names

- **"Prepaid gas"** is the one name for the gas a flow's entry requires, as in NEAR's documentation and near-sdk's `env::prepaid_gas()`: `min_prepaid_gas`, and `warn_prepaid_gas_above`, which replaces ADR 0002 D's `warn_budget_above`.
- **A unit the value doesn't show is in the name:** ADR 0002 E's `report_gas_above` is `report_gas_above_percent`, an integer percentage of a receipt's reservation. An absolute `Gas` can't work, since reservations differ per receipt.
- **The same opt-out at both levels:** `#[flow(unprofiled)]` on a flow and on the impl block. `#[flow(gas = "..")]` is a compile error naming it.
- **Floors and exact settings:** profiling's records and tags call what a `reserve_gas` or `exact_gas` asked for its `setting`, and mark the latter `exact`. `settings_below_usage` lists those below the gas used; `--check` rejects all but the exact ones, which it warns about.

### I. A profiling build's gas doesn't depend on its bounds

*Added later.* A profiling build compiled the lockfile's bounds in as constants, so new bounds changed its code, its size, and so the gas profiling measured: `profile` ran until the lockfile stopped changing, which it usually but not always did, and `--check` right after could fail. Now the build measures the same gas whatever bounds it has:

- **Numbers are data.** A profiling build keeps each number of the plan in memory (`Planned`), seven bits a byte with the eighth set, so the Wasm optimizer, which splits data at runs of zero bytes, gives the data the same size for any value. It reads each with a volatile load, so the compiler can't fold it. The code and the size stay the same; only the data's bytes differ. A release build keeps constants.
- **Calls' bounds are left out.** A profiling build doesn't enforce them, so it doesn't hold them.
- **Logs don't print the plan.** Trace lines print `????.? Tgas` for prepaid gas and every receipt reports its usage, with `????` for the numbers, so whether a line is logged and how long it is don't depend on the plan. The placeholders are as long as any real number, so a profiling build measures at least what a deployment's logs cost. The trace id is the seed in hex, whose encoding takes the same gas for every seed, not in Base58.
- **A new shape profiles once more.** Which calls a step plans for (how many awaited and detached calls, which were built with near-sdk's builder) changes the generated code. That is decided by the code, not by gas, so `profile` compares it before and after a pass and profiles again once when it changed (`Lockfile::reshapes`); it can't change twice.

Profiling twice gives the same lockfile.

## Consequences

- Settings can follow the data: per-item floors in joins, floors from state, settings in branches and helpers.
- The macro is about 340 lines smaller without the parsing, and D adds back about 60 for `#[flow(..)]`. The profiler grows by about 75 lines, mostly for the second pass.
- How a setting is planned depends on what the tests exercised, not only on the code. A setting larger in production than any test made it reverts its step, naming the call. Before, such a setting was a compile error.
- Unit-testing a setting's effect on the plan needs a lockfile fixture or a profiling run. Those tests moved to the profiler.
- A call or step no test reaches can't be fixed with a setting. Its flow needs a test or `#[flow(unprofiled)]`. This is the main cost for users, and D is what makes it acceptable.
- Unprofiled flows replace manual mode with a weaker but honest guarantee, per flow instead of per contract. A profiled contract can add a new flow unprofiled while it is being written.

## Alternatives considered

- **Keep parsing settings (ADR 0002 B as is).** It plans unreached calls from their settings, but it can't express settings that depend on data, and it keeps two sources for the plan.
- **Gas arguments as unit strings (`"200.5 Tgas"`), unit-named keys (`min_prepaid_gas_tgas = 200.5`) or suffixed literals (`200.5Tgas`, which rustc does pass to the macro).** Shorter, with fractions written naturally, but each needs its own parser and none accepts a named constant. G's `Gas` expressions are ordinary Rust.
- **Gas declared on interface methods as a plan**, `#[gas(5)]` on an `ext` trait method, made into a constant that `#[flow]` names by path. It would size unprofiled budgets without profiling. But it brings back the syntactic call analysis A removes, it fails for calls built in helpers, and a callee's cost often depends on arguments.
- **A lockfile from native tests**, a "settings only" profiling run over `FlowTester` tests. It keeps one plan source. But native runs can't measure the flow's own code, so every step would need a `reserve_gas!`, and every call still needs a test that reaches it. For need 2 that is more work than an unprofiled flow, and it guarantees no more than its settings.
- **A declared budget without gas weights.** The entry would check the user's figure, but the figure would still have to be split among receipts ahead of time, which needs per-step numbers again: the old manual mode.
- **Gas weights for finalizers too.** Simpler, but a greedy call could starve the receipt that releases locks. Fixed finalizer reservations are what keep a stuck flow out of the failure modes.
- **No opt-out at all.** It is the simplest, but it leaves contracts without sandbox tests unable to build for wasm, and flows that tests can't reach unable to ship.

## Open questions

- Should `min_prepaid_gas` also apply to profiled flows, as a floor whose surplus is shared by weight? Not now: it would make a profiled flow's resume steps take a share, which changes what its profiled calls get.
- Should a resume step's weight in an unprofiled flow be configurable? Not until a flow needs it. `.gas_weight(..)` on calls already tilts the split.

## Rollout

All shipped in #20:

1. A and B: runtime settings, recorded settings in the profiler and the second pass; re-profile the examples.
2. D, F and G: `#[flow(unprofiled, min_prepaid_gas = ..)]`, `#[flow(unprofiled)]`, the unprofiled resume weight, and removing `gas = "manual"`, with tests.
3. C, D and E documented in the README.
4. H: the renames, and removing `Call::gas(..)`.

Not covered, and not planned: the static gas of a call built with near-sdk's builder (A). The open questions above wait for a flow that needs them.
