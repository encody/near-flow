# Gas

How near-flow budgets a flow's gas, how `cargo near-flow profile` measures it, and how to
adjust what profiling can't see. The design is in [ADR 0002](adr/0002-gas-never-underestimates.md)
and [ADR 0007](adr/0007-gas-settings-are-profiled.md); the implementation in
[implementation.md §8](implementation.md#8-gas).

## The budget

Every flow has a budget: the prepaid gas its most expensive path needs, including
finalizers and the execution fee of every receipt it creates. The entry method checks it
before step 0 runs, so an underfunded transaction fails at once, naming the budget. Sizes
are charged at their bounds, except two the entry knows: its parameters, at their length,
and the arguments of the calls its own receipt schedules (outside loops), at what they
send. Those are checked again as each call is scheduled, which is still before anything
commits: a shortfall there reverts the whole receipt. A flow
whose budget exceeds the protocol's 1 Pgas limit doesn't compile. Each resume step's static
gas covers the rest of its path; awaited, forwarded and detached calls get their measured
gas as static gas. Calls built with near-sdk's builder (`.returns::<R>()` and friends) keep
the static gas set there, so their measured gas is reserved as a share of the receipt's
unused gas, which near-flow's own receipts don't take. They have no gas settings: set gas
on near-sdk's builder.

## Reading a budget

In native builds, every entry also records what its budget is made of: each receipt on
the most expensive path, its finalizer, the calls it makes, the fees for creating
receipts, and every size it charges. `FlowRun::budget()` returns it from a `FlowTester` run,
and printing it gives a table:

```rust
let run = t.start(|c| c.ft_on_transfer(bob(), U128(50), take_msg(0).try_into().unwrap()));
eprintln!("{}", run.budget());
```

```text
flow `ft_on_transfer` (near-flow-example-swap): 41.081 Tgas of prepaid gas
  the entry receipt                                          38.998 Tgas
    its code, profiled                                        2.003 Tgas
    reading the state's length                                0.057 Tgas
    loading and saving the state, with headroom               0.057 Tgas
    decoding the parameters, at their bound of 24716 bytes   18.389 Tgas
    awaiting into step 1                                     18.493 Tgas
      its finalizer, profiled                                 0.689 Tgas
      its finalizer passing the outcome on                    0.041 Tgas
      creating its resume receipt and finalizer               2.466 Tgas
      sending its continuation                                0.126 Tgas
      call 0's arguments and result                           0.638 Tgas
      ...
  `__flow_reject`, if the flow fails                          2.084 Tgas
```

Each line's terms follow it, indented, and add up to it (before rounding); a loop's, once per iteration of its
bound. The top lines add up to the budget, unless a `min_prepaid_gas` is more. Where the
flow can continue in several ways, the breakdown follows the most expensive, as the budget
does. A native build charges the parameters at their bound, where a wasm entry charges
them at their length, so a native budget can be larger than the one on chain.

`cargo near-flow budget` runs `cargo test` and lists the budget of every flow a native
test started, the largest of its runs; `cargo near-flow budget <flow>` prints that run's
breakdown. `-p <package>` runs only that package's tests (the list has every flow they started), and arguments after `--` go
to `cargo test`. Sandbox tests run Wasm, which records nothing: the budgets come from unit
tests that start flows with `FlowTester` or call their methods.

## Profiling: `flow-gas.lock`

The measurements live in `flow-gas.lock` beside the contract's `Cargo.toml`, written by
`cargo near-flow profile [--check] [--margin <percent>] [--min-margin <Tgas>] [-- <cargo test
arguments>]`. It runs `cargo test` with profiling on and records, per receipt and call, the
worst gas observed plus a margin: 20% by default, but at least 0.25 Tgas. Each receipt is
measured from the node's gas profile as its own code; creating the receipts it creates is
charged at the protocol's exact fees, which the profiler checks the sandbox charges. A call's
bound is what its static gas pays for: its receipt and every receipt it causes, but its own
execution fee. The contract-wide `__flow_note`, `__flow_reject` and `__flow_wrap` are
profiled from any test that creates them, and the lines they log (at most 512 bytes) are
charged by size; their code is near-flow's, so without a measurement they get a default
rather than a gap. They never read the contract's state, so the default is near-flow's own
code (0.25 Tgas, over twice what its sandbox tests measure) plus loading the contract's Wasm
at its size (about 1.1 Tgas per MB). The size is the one the profiler recorded
(`code_size`), else the one declared with `#[near_flow::flow(max_code_size = <bytes>)]`,
else the protocol's 4 MiB maximum: about 4.8 Tgas each, which the build warns about. The
profiler fails if one of them ever uses more than its default. Each step's bounds
carry a hash of its code. A wasm build fails if the lockfile has no bound for a receipt,
finalizer or call the flow creates, or if a step changed since it was profiled: defaults
would only be guesses. Moving a flow
within its file doesn't count as a change. Native builds (unit tests) get a warning instead
and use near-flow's defaults. The lockfile also records the cargo-near and rustc that built
the profiled Wasm (`cargo_near_version`, `rustc_version`), since other versions can build
other bytes: `--check` fails first, even if the tests fail, when others are installed. `--check` writes nothing and
fails if a
measurement exceeds its bound or a gas setting does, or if the profiled Wasm is larger than
`code_size`, for CI. A lockfile of another
format version fails the build; `cargo near-flow profile` replaces it. In this repository:
`cargo run -p cargo-near-flow -- near-flow profile -- -p near-flow-sandbox-tests`. The sandbox
tests run in `near_flow_profile::sandbox` (feature `sandbox`):

```rust
#[tokio::test]
async fn withdraw() -> anyhow::Result<()> {
    near_flow_profile::sandbox(async |sb| {
        let alice = sb.account("alice").await?; // a near-kit `SigningNear`
        let exchange = sb.deploy("exchange", "my-exchange").await?; // a package of the workspace
        // near-kit from here: `sb.near()` for views, an account to send.
        alice
            .transaction(exchange.account_id().clone())
            .add_action(FunctionCall::new("withdraw").args(json!({ "amount": "10" })).gas(Gas::from_tgas(300)))
            .await?
            .result()?;
        Ok(())
    })
    .await
}
```

`sb.deploy` builds the package with the installed
[`cargo near build`](https://github.com/near/cargo-near#installation), adding near-flow's
`profile` feature when profiling, and deploys it at a fixed name, as `sb.account` creates
accounts: names decide where accounts sit in the state trie, and so what reading them costs.
Each is a [near-kit](https://docs.rs/near-kit) `SigningNear` that signs as its account, a
contract's included; the node runs with [near-sandbox](https://docs.rs/near-sandbox).
`Build::package(..).features([..])` builds with some of the package's features. When the body
is done, even if it failed, the runner reads every transaction the sandbox ran from its RPC
and records the gas profiles of their receipts, so no transaction goes unmeasured (see
[`examples/sandbox-tests`](../examples/sandbox-tests)). The `profile` feature implies
`trace`, so the bounds hold for traced deployments. A wasm build of a contract with no
lockfile fails until it is profiled or opts out ([below](#unprofiled-flows)).

A profiling build measures the same gas whatever its lockfile holds, so profiling again
gives the same lockfile and `profile --check` passes after `profile`. It keeps each number of
the plan as data and reads it at run time, leaves out the calls' bounds, which it doesn't
enforce, and traces numbers that depend on the plan as `????`, reporting every receipt's
usage. Only a change to which calls the plan has, which the code decides, changes the
build's code: `profile` then profiles once more with the new plan.

## Gas settings

Where profiling can't see the worst case (a callee that differs from the one tests use, a
callee's stated gas requirement, state larger than in tests), set gas at the cost site:

| Setting | Applies to | Effect |
| --- | --- | --- |
| `.reserve_gas(g)` | an `ext_awaitable` call | at least `g`: the larger of `g` and the profiled bound |
| `#[reserve_gas(g)]` | an `ext` interface method | each of its calls starts with `.reserve_gas(g)`, for a callee that needs more gas than it uses |
| `#[exact_gas(g)]` | an `ext` interface method | each of its calls starts with `.exact_gas(g)`, for a callee the caller chooses: near-flow-ext-nep's receiver hooks (`ft_on_transfer` and the like) declare 0, so their caller supplies the gas |
| `.exact_gas(g)` | an `ext_awaitable` call | exactly `g`, whatever was profiled; 0 for a call whose gas is the caller's to attach |
| `near_flow::reserve_gas!(g);` | the step it's in | the step's receipt needs at least `g` |
| `near_flow::exact_gas!(g);` | the step it's in | the step's receipt gets exactly `g` |

Calls and steps follow one rule: `reserve_gas` settings add up, as a floor, so each helper
can declare its own part; `exact_gas` wins over every floor, whatever the order; of two
`exact_gas` settings, the last wins. Outside flow code, `reserve_gas!` and `exact_gas!` do nothing, so a plain method two
flows share ([ADR 0008](adr/0008-a-receipt-runs-one-flow.md)) may hold one. Written in an unprofiled flow, whose steps share unused
gas instead of reserving it, they are a compile error.

Settings are runtime values ([ADR 0007](adr/0007-gas-settings-are-profiled.md)): any expression (`Gas::from_tgas(self.n)`, a
per-item floor inside a join), written anywhere in the step's code, helpers included.
`cargo near-flow profile` records them with the gas used, so a setting counts once a
profiled test makes the call or runs the step with it. After a setting grows, the first
run can fail a test that runs a flow at its exact budget; the profiler keeps what it saw
and runs again. In production, a call that asks for more gas than its flow reserved for
it, because no profiled test made it with a setting that large, panics when it is
scheduled, reverting the step, rather than taking gas the rest of the flow needs. An
`exact_gas` below the gas used gives a profiling warning. A setting doesn't stand in for a
measurement: a call or step no test reaches is still a gap.

A call into a contract the flow doesn't know, such as a NEP-141 receiver's `ft_on_transfer`,
shouldn't reserve what the tests' receivers happened to use: every caller would pay for
it. `.exact_gas(Gas::from_gas(0))` reserves nothing; with the default weight, the call
gets whatever the caller attached beyond the flow's budget (near-flow's own receipts take
no share), as `ft_transfer_call` does by convention. near-flow-ext-nep's receiver hooks
declare it in their interfaces (`#[exact_gas]`), so their calls need nothing written.
Profiling warns that it is below the gas used, which is the point.

## Calls that come back

A call can come back to its own call site: a flow that awaits itself, flows that await
each other, a callee that calls back. Each time it does, the flow's entry runs again, and
demands its budget again. So a recursive call reserves gas for how deep it goes, with
`.reserve_depth::<N>()` ([ADR 0010](adr/0010-calls-that-come-back.md)):

```rust
match ext_probe::ext_awaitable(env::current_account_id())
    .descend(depth - 1)
    .reserve_depth::<3>()
    .await
```

`N` is how many times the call may come back to this call site, nested, inside the call.
Every awaited call has a depth, 0 by default. Profiling sees where a call site comes back,
through any contracts, and fails if a test nests it deeper than its depth, or if no test
makes a call with a depth of 1 or more come back. It records the gas each level of the
recursion burns outside the flow's own receipts.

A flow with a depth has two figures:

- **its minimum**, without the depths, which its entry demands: the flow itself can't run
  out of gas halfway;
- **its budget**, the minimum plus, per call with `.reserve_depth::<N>()`, `N + 1` levels,
  each the minimum plus what the level burns elsewhere. Attaching it guarantees the depth.

An entry refused for too little gas names both. The receipts on the way to a call with a
depth pass their unused gas down to it, across `.await`s, by weight: the call gets a weight
of what it reserves, the resume receipt one of what the receipts after it reserve, and every
other call in those receipts 0, whatever its `.gas_weight`. A call that needs more than its
profiled gas there says so with `.reserve_gas` or `.exact_gas`. A call with a depth has no
static gas, so it can't have `.exact_gas`; it is only for calls started with
`ext_awaitable`, and only for awaited ones.

**`.reserve_depth` sizes gas; it doesn't end a recursion.** A recursive flow ends by its
own base case (`if depth == 0 { return 0; }`). Deeper than `N`, a level runs on whatever gas
reaches it, and the first that can't start is refused, which the level above sees as a
failed call and has to handle. Don't rely on running out of gas to stop a recursion: a
refused level does nothing, and a failed call is an error, not a base case.

A flow awaiting another flow is a call whose callee needs more than it burns: a flow's
entry demands its minimum. State it on the interface, `#[reserve_gas(g)]`, with `g` at
least the callee's minimum, which its refusal message names.

## Sizes

Costs that grow with a size are charged at the size's bound, so no input the tests didn't
use can exceed the budget: a call's arguments and result at their types' bounds
(`MaxJsonLen`, `MaxBorshSize`, from the interface method's signature), the flow's
parameters and outcome at theirs, the continuation at what it carries' bound. A type
without a bound is charged at its cap: `#[flow(max_args_len = ..)]` (64 KiB by default) for
arguments and parameters, the result cap for results and the outcome,
`#[flow(max_continuation_len = ..)]` (16 KiB) for `#[flow(unbounded)]` locals. Each byte is
priced at the costliest shape per byte near-flow's sandbox tests measure on its probe, plus
20% for other builds (`near_flow::config::prices`: 0.7 Tgas a KiB to decode JSON); the
sending receipt reserves encoding and sending, the resume decoding, and a call's static gas
the callee's fees for returning its result. Bounded argument and result types in your
interfaces keep budgets small. Every charge is a ceiling: a longer result is `TooLong`, and
longer arguments (awaited, detached or forwarded), continuation or outcome fail the flow
where they arise, reverting that step. Each receipt reads the length of the contract's
`STATE`, and one that runs code using `self` (the entry always does) reserves for reading,
decoding, encoding and writing it at that length plus `#[flow(state_headroom = ..)]` (25%
by default). The length is the stored state's when the receipt plans: growth after that,
the flow's own included, must fit the headroom. The entry's budget check fails outright, with
the state's size, past 1 Pgas. `cargo near-flow check-wasm <release.wasm>` fails when the
release Wasm is larger than the profiled one, since contract loading is charged per byte, or
when another Rust compiler built it than the lockfile's `rustc_version`, since other code uses
other gas: the Wasm names its compiler's commit in the standard library's source paths. Build
the release Wasm the way the profiled one was, with `cargo near build` of the same cargo-near
version: a plain `cargo build` skips wasm-opt and comes out larger. A reproducible build uses
its image's Rust, whatever rust-toolchain.toml says, so profile with that Rust too.

## Warnings and reports

A flow that needs more than 500 Tgas of prepaid gas, with the depths its calls reserve, gives a compile warning, since a
contract calling the flow needs room for its own receipts (`#[flow(warn_prepaid_gas_above = Gas::from_tgas(300))]`, any `Gas`
expression the compiler can evaluate). The warning gives the budget as far as the macro
knows it: before sizes, counting bounds written as constants as 1, and without a
`min_prepaid_gas`; it names which of these make up the rest. In production, a
resume receipt or finalizer whose own code uses more than 90% of what its reservation left
it, past the static gas and fees of the receipts it creates
(`#[flow(report_gas_above_percent = <percent>)]`), logs `near-flow: <flow> <id>: step 2 used 93% of
the 1.2 Tgas reserved for its own code`: a finalizer directly, a resume step in the next
resume's first line or, when the flow ends there, in a `__flow_note` receipt, whose gas
every flow reserves on its ending paths. It catches state, inputs or callees outgrowing
what was profiled: what to do about it is in [production.md](production.md#gas-reports).

## Unprofiled flows

A flow that no test reaches, or every flow of a contract without sandbox tests, can opt
out of profiling: `#[flow(unprofiled)]` on the flow, or
`#[near_flow::flow(unprofiled)]` on the impl block ([ADR 0007](adr/0007-gas-settings-are-profiled.md)). Its receipts get
`near_flow::config`'s defaults, its calls the gas their own settings ask for, and its
resume steps share unused gas with the calls, as a hand-written callback does. Its
finalizers keep fixed reservations, so a failure is always
reported; but a resume step can run out of gas, which reverts it after the calls before
it committed, without the compensation written in it. The entry checks only for the
defaults; `#[flow(unprofiled, min_prepaid_gas = Gas::from_tgas(200))]` raises that check
(a floor the flow may spend past, not a cap; any constant `Gas` expression). `reserve_gas!` and
`exact_gas!` have no effect in an unprofiled flow. A contract whose flows are all
unprofiled needs no lockfile; it has no recorded code size either, so declare its largest
Wasm with `max_code_size` to avoid the 4 MiB defaults [above](#profiling-flow-gaslock).
