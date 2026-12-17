# ADR 0010: Calls into flows, and calls that come back

- **Status:** Accepted
- **Date:** 2026-12-17
- **Amends:** [ADR 0002](0002-gas-never-underestimates.md), the entry's budget check; [ADR 0007](0007-gas-settings-are-profiled.md), what profiling records for a call
- **Issue:** [#74](https://github.com/encody/near-flow/issues/74)

## Context

A flow's entry refuses to start unless its prepaid gas covers its budget: every receipt it can create, at their worst, so it can't run out of gas halfway (ADR 0002). Profiling sets a call's bound to the gas the call's receipts *burnt* in tests (ADR 0007). The two meet badly when the callee is itself a flow, because a flow's entry demands its budget, which is more than it burns.

The probe shows it:

- **A flow awaiting another flow.** `ask_flow` awaits `descend(0)`, a flow that makes no call. `ask_flow`'s budget is 13.6 Tgas, since `descend(0)` burns about 3 Tgas. But `descend`'s entry demands 35.2 Tgas, so with `ask_flow`'s budget attached, and even with 30 Tgas more, `descend` refuses. Tests attach 300 Tgas, so none noticed: the callee lived on the share of unused gas.
- **A flow awaiting itself.** `descend(depth)` awaits `descend(depth - 1)` on its own account. Profiling settles: the call's bound is what the deepest tested chain burnt (22.2 Tgas), which doesn't depend on what was attached. But the budget, 35.1 Tgas, doesn't cover one level: the inner entry also demands 35.1 Tgas, and gets 22.2 Tgas plus a share. Recursion only works on surplus gas, about 18 Tgas a level: depth 16 at 300 Tgas, 13 levels at 200. Raising the call's bound to the callee's budget can't fix it: that budget includes the bound, so no finite value satisfies it.
- **Failure is clean.** A level without enough gas is refused at its entry before running anything, and the level above resumes with a failed call.

Recursion can also come from code near-flow can't see: a third-party contract that calls back into the flow's contract (reentrancy), possibly through others: A → B → C → A. Deciding from source whether a program recurses is undecidable in general, and impossible for code that isn't there.

Resource analysis has two answers for recursion:

- **A declared bound.** Worst-case execution time (WCET) analysis needs a bound on every loop and recursion, and takes it as an annotation, for recursion at the call site. Cost analysis of smart contracts (GASTAP) writes the cost as a recurrence, cost(d) = level + cost(d − 1), and solves it as a function of the input.
- **Fuel.** Ethereum forwards at most 63/64 of the remaining gas to a call (EIP-150), so deep recursion runs out, and the revert undoes it. NEAR's equivalent is a call's weight: its share of the gas left unused, which near-flow already gives every call, and which `ft_transfer_call` receivers live on.

near-flow can't use fuel alone: without atomic transactions, a flow that runs out halfway leaves its steps committed. It needs both: a declared bound, to size the budget up front, and fuel, to carry what is left down the chain.

## Decision

### A. A call into a flow is a callee that states a requirement

near-flow doesn't treat a call differently because its callee is a flow. A callee that needs more gas than it burns says so on its interface, as NEP-141's receiver hooks already do: `#[reserve_gas(g)]` on the `ext` method. For a flow, `g` is the callee's minimum (D), which [#72](https://github.com/encody/near-flow/issues/72) makes readable in code from the callee's crate. Without it, the interface's author writes the number.

The profiler doesn't look for flows among callees. It records what the call burnt, as for any call; the interface's setting is a floor on top, as for any call.

### B. Every `.await` has a depth; the default is 0

`.reserve_depth::<N>()` on an awaited call to any contract, started with `ext_awaitable`, reserves gas for this same call site to run again, nested, up to `N` times inside this call. A call without it has depth 0: no gas is reserved for it to come back to this site. Nothing counts levels in production: a deeper chain runs if enough gas reaches it, and is refused where it runs out (D).

```rust
let below = ext_probe::ext_awaitable(env::current_account_id())
    .descend(depth - 1)
    .reserve_depth::<8>()
    .await;
```

`N` is a const generic, as in `join_all::<N>`: a method, so it is found and written like `.reserve_gas(g)`, but a constant, since a depth that varied with data would make the budget vary too. The method still knows `N` at run time, so profiling records it with the call, as it records other settings (ADR 0007), and it works wherever the call is built, helpers included. A call site's `N` can't change without its code changing, and changed code is profiled again, so production always asks for the depth that was recorded.

The depth counts how often the *call site* recurs, not a function, so it covers a flow calling itself, flows calling each other (A → B → A → B), and a third party calling back, the same way. It doesn't matter whether the target is this contract or another.

### C. Where a call recurs is observed; what a level costs is computed

A **level** of a call is one trip from the call site back to the same call site.

**Profiling observes the recursion.** Each near-flow receipt's tag names its flow, step and call, so the profiler sees where the same call site appears again inside a call's receipts, through any number of contracts, third-party ones included. No source analysis is involved. For each call site it records:

- **the deepest nesting a test reached;**
- **the call's gas per level:** what the receipts of one level burnt, leaving out the nested level below it and this flow's own receipts. That is the part of a level near-flow can't plan: other contracts' code. Like every bound, it is gas burnt, so it doesn't depend on how much gas the tests attached (ADR 0007 I). Where the call has a floor (A), the callee's stated need, the gas per level is at least that. A call straight back into the flow has none: its callee is the flow, whose minimum the level already counts.

**The macro computes L** from the lockfile, as it computes budgets: **L = the flow's minimum (D below) + the call's gas per level**. A level holds back its own receipts' reservations, which D already counts, plus what the other contracts in the level need.

L is not measured as "gas attached into a level minus gas attached to the next one". A level that makes another call in the same step shares its unused gas with that call, so the difference counts gas the level was given, not gas it needs: 160 Tgas instead of 21 in one example. It would also depend on how much gas the tests attached. Nor is it measured from the reservations a profiling build logs: those come from the lockfile, so each profile would change the next.

The rules:

- A call with `.reserve_depth::<N>()` reserves `(N + 1) × L`.
- A call with the default depth 0 reserves what it does today: its measured gas, or its interface's floor.
- **A test that nests a call site deeper than its `.reserve_depth` fails profiling,** naming the site and the depth it reached. That is how a declaration stays honest, and how an unexpected reentrant path is found, whenever a test exercises it.
- **A `.reserve_depth::<N>()` with N ≥ 1 that no test made recur fails profiling** as a gap (ADR 0007 B), naming the call site: add a test where the callee calls back, with a mock if the real one can't be deployed, or reserve no depth. An unmeasured level would be a number nobody checked, and the guarantee rests on it.

### D. The entry demands its minimum; the budget guarantees the depth

A level can't tell whether it is the top of a chain or nested in one, so its entry can't demand the whole chain's gas. Each flow gets two figures:

- **The minimum (D):** the budget with every call that reserves a depth of 1 or more counted at 0. The entry demands this. It covers the flow's own receipts and its depth-0 calls, so the flow itself still can't run out of gas halfway.
- **The budget (B):** the minimum plus `(N + 1) × L` for each `.reserve_depth::<N>()` call. Attaching it guarantees that depth.

**Gas left over is passed down by weight.** A receipt can't compute, while it schedules its calls, what it will still burn after them (saving the contract's state, for one), so it can't give a call "everything it doesn't hold back" as static gas. The protocol can: a call's weight is its share of the gas a receipt leaves unused, worked out once the receipt has ended (NEP-264). So a call that reserves a depth of 1 or more has no static gas, and a weight of its reservation, `(N + 1) × L`. Funded with B, it gets at least that; at a nested level, it gets whatever reached that level less what the level holds back. Each level holds back at most L, so every level up to the declared depth gets at least its minimum.

In a receipt that passes gas down, every other call has a weight of 0, whatever its `.gas_weight`: no share is split off. That costs nothing near-flow guarantees. Every call's need is reserved as static gas; a share is gas beyond the budget, which a test-covered flow never needs. A callee that lives on its share, like an `exact_gas(0)` NEP-141 receiver hook, gets fixed gas with `.exact_gas(g)` instead. A call near-sdk's builder built keeps the weight it was built with, as near-flow can't change it; that is why `.reserve_depth` is only on calls started with `ext_awaitable`. A call that reserves a depth can't have `.exact_gas`, since its gas is what is passed down.

**It crosses `.await`s.** A profiled resume receipt gets only its planned floor (weight 0), so gas passed down would stop at the first `.await` before the recursive call. A receipt on the way to a step that makes a call reserving a depth gives its resume receipt, on top of that floor, a weight of what the receipts after it reserve for depth calls: the full budget's reservation for the resume receipt less the minimum's. The weights split the unused gas in proportion to what each part still needs, which also covers a depth call in a loop or a `join_all`: each iteration's call gets its reservation, and the resume receipt the remaining iterations'. Two such calls in one step split it the same way.

A level that gets less than its minimum is refused, and the level above handles a failed call, as with any callee that fails.

For a flow with no `.reserve_depth` above 0, D = B and nothing changes, not even how its receipts are funded. The entry's refusal, and #72, report both figures when they differ.

Counting the recursive call at 0 in D also removes a circular definition. A self-recursive flow's minimum would otherwise include its own minimum. Two flows calling each other through interfaces that declare each other's minimum at depth 0 still form a cycle of constants. That is a compile error, which points at the missing `.reserve_depth`.

### E. `.reserve_depth` sizes gas; it doesn't control flow

A recursive flow ends by its own base case: `if depth == 0 { return 0; }`. `.reserve_depth` only decides how much gas is set aside. A chain that reaches the limit, or gas that runs out, is an error the caller sees as a failed call. It is not a way to stop: a refused level does nothing, and the level above has to handle the failure. Code that relies on running out of gas to end a recursion is a bug. The guide says so where it introduces `.reserve_depth`.

## Consequences

- Flows can await flows, their own included, with a budget that holds. Recursion has a guarantee up to a declared depth, and fails cleanly past it.
- Every awaited call is treated alike. A third party that calls back unexpectedly costs nothing extra to defend against: its nested level lives on leftover gas, or is refused.
- A recursive flow pays for its declared depth whether or not a call goes that deep. That is the price of a static budget. A budget computed from arguments (a declared decreasing measure) could do better, and can come later.
- A flow awaiting a flow needs the callee's minimum on its interface. Until #72, that is a number copied from the callee's lockfile or its refusal message.
- Profiling observes recursion only on paths tests exercise, like every bound it records. In production, a deeper path than declared is refused at the level that runs out.
- Reserving a depth needs a test where the call site recurs, which for a third-party callee means a mock that calls back.
- In a flow that reserves a depth, the steps leading to that call hand their unused gas onward instead of returning it, so a transaction refunds less until the chain ends. The total is the same.
- In those steps, other calls get no share of unused gas. A callee that needs more than its profiled gas states it with `.exact_gas` or `.reserve_gas`.

## Alternatives considered

- **The profiler bounds calls into flows by the callee's budget**, which the entry would log. That makes the profiler treat a call to a flow differently from any other call, and it can't bound recursion: the bound would include itself.
- **An attribute, `#[max_depth(N)]`.** Rust doesn't accept attributes on expressions, an `.await` can be anywhere in one, and an attribute is neither discoverable nor like the other settings.
- **A runtime value, `.reserve_depth(n)`.** It would allow `.reserve_depth(depth - 1)`, but the budget has to cover the largest value profiled anyway, so it saves nothing at the entry, and it adds a value that can exceed the plan.
- **The name `max_depth`.** "Max" promises a cap, and in production there is none: a chain deeper than `N` still runs if enough gas reaches it. `reserve_depth` says what it does, like `reserve_gas`: it reserves gas for `N` nested levels, a floor and not a ceiling.
- **A depth on the flow (`#[flow(max_depth = ..)]`)** instead of the call site. Mutual recursion and third-party reentrancy are paths, not functions: a call site is what recurs. WCET tools put recursion bounds on call sites for the same reason.
- **Recursive flows must be unprofiled.** Simple, but it gives up the guarantee where it is most useful.
- **Passing gas down as static gas.** Exact in principle, but a receipt doesn't know what it will still burn when it schedules its calls; the protocol's weights do the same split exactly, at the end of the receipt.
- **No reserved depth in a loop or `join_all`.** Unneeded: weights in proportion to each part's reservation split the gas between this iteration and the rest.
- **Fuel alone (EIP-150 style).** Safe on Ethereum because a transaction reverts as a whole. A NEAR flow's steps commit one by one, so near-flow must check up front.
- **Measuring L as gas attached into a level minus gas attached out of it.** It counts shares of unused gas a level was given but didn't need, and depends on how much gas the tests attached.
- **Detecting recursion in the source.** It misses A → B → C → A through code we can't see, and the general problem is undecidable. The profiler observes recursion instead, and the run-time check makes an unobserved one safe.
