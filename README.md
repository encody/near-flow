# near-flow

`async`/`.await` cross-contract calls for NEAR contracts, as a companion crate to
[`near-sdk`](https://docs.rs/near-sdk). Design: [ADR 0001](docs/adr/0001-near-flow.md); how it works: [docs/implementation.md](docs/implementation.md).

```rust
#[near_flow::ext(ext_ft)]                                // wraps near-sdk's #[ext_contract(ext_ft)]
trait FungibleToken {
    fn ft_transfer(&mut self, receiver_id: AccountId, amount: U128, memo: Option<BoundedString<256>>);
    fn ft_balance_of(&self, account_id: AccountId) -> U128;
}

#[near_flow::flow] // above #[near]
#[near]
impl Exchange {
    pub async fn withdraw(&mut self, token: AccountId, amount: U128) -> Result<U128, WithdrawError> {
        let user = env::predecessor_account_id();
        self.debit(&user, &token, amount.0)?;                    // the contract's own balance logic

        let Ok(_) = ext_ft::ext_awaitable(token.clone())         // typed sibling of near-sdk's ext()
            .ft_transfer(user.clone(), amount, None)             // pick the method
            .deposit(ONE_YOCTO)                                  // then configure the call
            .await                                               // receipt boundary; Ok(_): committed, return value ignored
        else {
            self.credit(&user, &token, amount.0);                // reverted: refund, in plain sight
            return Err(WithdrawError::TransferFailed);
        };

        Ok(amount)                                               // the tokens left; the debit stands
    }
}
```

Each `.await` is a receipt boundary. The macro splits the body into steps, carries the
locals that live across each `.await` in the callback arguments, and generates
`#[private]` `__flow_<name>_resume` / `__flow_<name>_finalize` methods. Compensation is
ordinary code in the branch that handles a call's result; there is no compensation
primitive.

**Receipt topology.** Each step schedules its own next call (a near-sdk `Promise` can't be
serialized and handed to another receipt): an awaiting step schedules the call, a resume
after it and a finalizer after that, and returns the finalizer. Finalizers nest; when the
flow ends they unwind one per block, passing a `FlowOutcome` up, and only the outermost
one (attached by the entry method) returns the value or schedules `__flow_reject`. A
finalizer that sees its resume step panic releases the flow's locks and reports a failure.
`.forward()` after an `.await` goes through the contract-wide `__flow_wrap`.

## Crates

| Path | What |
| --- | --- |
| `near-flow` | Runtime: `Call<R>`, `join!`, `join_at_most`, `Reverted` / `Unreadable`, `Locks`, `drain`, `FlowTester` |
| `near-flow-macros` | `#[flow]` (lowering) and `#[ext]` (typed interfaces) |
| `near-flow-profile` | The `flow-gas.lock` format, and `record` for sandbox tests (feature `sandbox`) |
| `near-flow-standards` | Bounded `#[ext]` interfaces for NEP-141 (with NEP-148), NEP-145, NEP-171 (with NEP-177, 178, 181, 199) and NEP-245 |
| `near-flow-mpc-signer` | A bounded `#[ext]` interface for NEAR's MPC signer (`v1.signer`, chain signatures), which has no NEP |
| `cargo-near-flow` | `cargo near-flow profile`: measures flows' gas into `flow-gas.lock` |
| `examples/exchange` | The ADR's withdrawal example, plus `join!`, locks, awaiting branches, `.forward()` |
| `examples/fungible-token` | A NEP-141 token (with NEP-145, 148 and 300) whose `ft_transfer_call` is one flow, in place of `ft_resolve_transfer` |
| `examples/swap` | Atomic swaps between two NEP-141 tokens: the take is a flow in `ft_on_transfer`, with its compensations under each `.await` |
| `examples/mock-ft`, `examples/mock-receiver`, `examples/mock-signer`, `examples/probe` | Contracts for the sandbox tests |
| `examples/sandbox-tests` | End-to-end tests on a NEAR sandbox node |

## The API in brief

- **Typed calls.** `#[near_flow::ext(ext_ft)]` replaces `#[ext_contract(ext_ft)]` and
  expands to it. `ext_ft::ext(..)` is near-sdk's untyped builder, unchanged;
  `ext_ft::ext_awaitable(account)` is the typed one, whose methods return `Call<R>`. Set
  `.deposit(..)`, `.reserve_gas(..)`, `.exact_gas(..)` and `.gas_weight(..)` after the method; they are applied with
  near-sdk's `with_*` setters, and arguments are encoded by near-sdk's generated method.
  Results decode as JSON unless the method has `#[result_serializer(borsh)]`.
  `near-flow-standards` has these interfaces for NEAR's token standards
  (`ft::ext_ft_core`, `nft::ext_nft_core`, `mt::ext_mt_core`,
  `storage::ext_storage_management`, ..), with every argument and result bounded, and
  `near-flow-mpc-signer` one for the MPC signer (`ext_mpc_signer`).
- **Untyped promises** become awaitable at the end of the chain: `.returns::<R>()` (JSON),
  `.returns_borsh::<R>()` or `.returns_raw()`. `.raw()` on a typed call skips decoding.
  `Call<R>` converts back into a `Promise` / `PromiseOrValue<R>`.
- **Results.** Every awaited call resolves to `CallResult<T> =
  Result<Result<T, Unreadable>, Reverted>`, `T = ()` included (empty or `null` decodes to
  `()`, anything else is `Unreadable`). The outer `Err` means the callee reverted; decide
  compensation on that layer only, typically with `let Ok(_) = call.await else { .. }`.
  A bare `call.await?;` warns (`#[must_use]`); near-flow ships no `From<Unreadable>` impls.
- **Result length cap.** 16 KiB by default; set it per contract
  (`#[flow(max_result_len = N)]`) or per interface method (`#[max_result_len(N)]`), and it is
  lowered to the result type's bound when it has one (`MaxJsonLen`, or `MaxBorshSize` for
  Borsh results). The flow's budget is charged for it, so a call can only lower it
  (`.max_result_len(N)`). The planner reads a method's cap and bounds from the call as written
  in the `.await` (`ext_ft::ext_awaitable(token).ft_balance_of(..)`); a call built elsewhere,
  in a helper or a `let`, is charged and read at the contract's cap. Longer results are `Unreadable::TooLong`, including JSON padded
  with whitespace.
- **`join!(a, b).await`** resolves to a tuple of per-call results, and
  **`join_at_most::<N, _>(calls).await`** to a `BoundedVec<_, N>` of the results of the first `N` calls,
  all in one step. Calls past `N` are never sent, so check the count first if they matter; `N`
  is not a concurrency limit. `N` times the receipts per call is at most 128, and the budget
  covers all `N` calls however many are sent. Write it in the `.await` itself.
  **`return call.forward()`** is a tail call (the flow's locks are released first).
  **`call.detach()`** is fire-and-forget.
- **Loops.** A loop containing `.await` states how many times it may run, and stops there:

  ```rust
  if orders.len() > 10 { return Err(TooMany); } // refuse up front, if stopping early isn't fine
  #[max_iterations(10)]
  for order in orders {
      let Ok(_) = ext_ft::ext_awaitable(order.token).ft_transfer(..).await else { /* compensate */ };
  }
  ```

  The bound works like `.take(10)` on a `for` loop's items (carried in a `BoundedVec<_, 10>`,
  so they need a size bound) and like
  `iter < 10 &&` before a `while` condition: after 10 iterations the loop ends, its condition
  isn't evaluated again, and the code after it runs. `while`, `while let`, `loop`, `break`,
  `continue`, labels and nested loops work; a bounded loop has no value (`break value`), since
  it may stop at its bound. Each iteration's `.await` costs a step, so independent calls belong
  in `join_at_most`.

  Stopping at a bound is silent, and a `for` loop or `join_at_most` drops what's past it
  (`drain(..)` empties its collection), so check the length first wherever dropping would be
  wrong. Reaching a bound appears in the trace (`loop at src/lib.rs:42 reached its bound (10)`,
  with the `trace` feature and in `FlowTester::trace`). It is only known after the step's code
  has run, so it is written in the next resume's first line, or by a `__flow_note` receipt
  when the flow ends there; its gas is in every build's budget, so tracing can't make a step
  fail. `#[max_iterations(0)]` doesn't compile.
- **Compensation** goes in a `let ... else` or `match` directly on the `.await`, and
  commits with that step. A panic reverts only the step that panicked; the finalizer
  undoes nothing (after a successful transfer, the debit correctly stands).
- **`Err`**: in step 0 it reverts the transaction (like near-sdk's `#[handle_result]`);
  in a later step the step commits (including any refund), then the flow fails through
  `__flow_reject`.
- **Locks.** `self.locks.acquire(&k)?` records the current flow as the holder. Locks are
  released when the flow ends (`Ok`, `Err` or a panic); `release(&k)` frees one early.
- **Debug tracing.** With near-flow's `trace` feature, every generated receipt writes one
  log line, before any user code runs, naming the source location (entry, the `.await` a
  step resumed from, the exit a flow ended on), the callee and whether it committed, and
  the prepaid gas. Every line carries the flow's id, so an explorer search finds all of
  its receipts. Values are never logged. Enable it only from the contract crate:

  ```toml
  [features]
  trace = ["near-flow/trace"]
  ```

  Without the feature the tracing code and strings are compiled out. Features unify
  across one `cargo build`, so build a traced contract on its own.
- **Gas.** Every flow has a budget: the prepaid gas its most expensive path needs, including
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
  rather than a gap. Each step's bounds
  carry a hash of its code. A wasm build fails if the lockfile has no bound for a receipt,
  finalizer or call the flow creates, or if a step changed since it was profiled: defaults
  would only be guesses. Moving a flow
  within its file doesn't count as a change. Native builds (unit tests) get a warning instead
  and use near-flow's defaults. `--check` writes nothing and fails if a
  measurement exceeds its bound or a gas setting does, for CI. A lockfile of another
  format version fails the build; `cargo near-flow profile` replaces it. In this repository:
  `cargo run -p cargo-near-flow -- near-flow profile -- -p near-flow-sandbox-tests`. The sandbox
  tests must cooperate: build the contracts with `--features near-flow/profile` when
  `near_flow_profile::profiling()` is true, and pass every transaction result to
  `near_flow_profile::record(&worker, &result).await`, which reads the receipts' gas profiles
  from the sandbox's RPC (see `examples/sandbox-tests`). The `profile` feature implies
  `trace`, so the bounds hold for traced deployments. A wasm build of a contract with no
  lockfile fails until it is profiled or opts out (below).

  Where profiling can't see the worst case (a callee that differs from the one tests use, a
  callee's stated gas requirement, state larger than in tests), set gas at the cost site:

  | Setting | Applies to | Effect |
  | --- | --- | --- |
  | `.reserve_gas(g)` | an `ext_awaitable` call | at least `g`: the larger of `g` and the profiled bound |
  | `#[reserve_gas(g)]` | an `ext` interface method | each of its calls starts with `.reserve_gas(g)`, for a callee that needs more gas than it uses |
  | `#[exact_gas(g)]` | an `ext` interface method | each of its calls starts with `.exact_gas(g)`, for a callee the caller chooses: near-flow-standards' receiver hooks (`ft_on_transfer` and the like) declare 0, so their caller supplies the gas |
  | `.exact_gas(g)` | an `ext_awaitable` call | exactly `g`, whatever was profiled; 0 for a call whose gas is the caller's to attach |
  | `near_flow::reserve_gas!(g);` | the step it's in | the step's receipt needs at least `g` |
  | `near_flow::exact_gas!(g);` | the step it's in | the step's receipt gets exactly `g` |

  Calls and steps follow one rule: `reserve_gas` settings add up, as a floor, so each helper
  can declare its own part; `exact_gas` wins over every floor, whatever the order; of two
  `exact_gas` settings, the last wins. Outside flow code, `reserve_gas!` and `exact_gas!` do nothing, so a plain method two
  flows share (ADR 0008) may hold one. Written in an unprofiled flow, whose steps share unused
  gas instead of reserving it, they are a compile error.

  Settings are runtime values (ADR 0007): any expression (`Gas::from_tgas(self.n)`, a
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
  no share), as `ft_transfer_call` does by convention. near-flow-standards' receiver hooks
  declare it in their interfaces (`#[exact_gas]`), so their calls need nothing written.
  Profiling warns that it is below the gas used, which is the point.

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
  release Wasm is larger than the profiled one, since contract loading is charged per byte.

  A flow that needs more than 500 Tgas of prepaid gas gives a compile warning, since a
  contract calling the flow needs room for its own receipts (`#[flow(warn_prepaid_gas_above = Gas::from_tgas(300))]`, any `Gas`
  expression the compiler can evaluate). In production, a
  resume receipt or finalizer whose own code uses more than 90% of what its reservation left
  it, past the static gas and fees of the receipts it creates
  (`#[flow(report_gas_above_percent = <percent>)]`), logs `near-flow: <flow> <id>: step 2 used 93% of
  the 1.2 Tgas reserved for its own code`: a finalizer directly, a resume step in the next
  resume's first line or, when the flow ends there, in a `__flow_note` receipt, whose gas
  every flow reserves on its ending paths. It catches state, inputs or callees outgrowing
  what was profiled.

  A flow that no test reaches, or every flow of a contract without sandbox tests, can opt
  out of profiling: `#[flow(unprofiled)]` on the flow, or
  `#[near_flow::flow(unprofiled)]` on the impl block (ADR 0007). Its receipts get
  `near_flow::config`'s defaults, its calls the gas their own settings ask for, and its
  resume steps share unused gas with the calls, as a hand-written callback does. Its
  finalizers keep fixed reservations, so locks are always released and a failure always
  reported; but a resume step can run out of gas, which reverts it after the calls before
  it committed, without the compensation written in it. The entry checks only for the
  defaults; `#[flow(unprofiled, min_prepaid_gas = Gas::from_tgas(200))]` raises that check
  (a floor the flow may spend past, not a cap; any constant `Gas` expression). `reserve_gas!` and
  `exact_gas!` have no effect in an unprofiled flow. A contract whose flows are all
  unprofiled needs no lockfile.
- **Plain methods.** Methods that aren't `async` are near-sdk methods, untouched, for
  anything that needs control of every receipt. An `ext` interface's `Call` converts into a
  `Promise` for them. They don't take near-flow's locks: one that touches state a flow
  locks checks `locks.is_locked(&k)` itself. Drains don't affect them.
- **Upgrades.** Drain a contract's flows before deploying new code, with the primitives in
  `near_flow::drain`, exposed in the contract's own admin methods (see `examples/exchange`):
  1. `drain::start()` rejects new flows (other methods are unaffected);
  2. poll `drain::is_complete(drain::DEFAULT_STALE_AFTER_BLOCKS)` until true (normally seconds);
  3. deploy, in one transaction with a call to a migration method in the new code that calls
     `drain::assert_drained()` and then `drain::stop()`. `assert_drained` panics unless a drain
     is in progress and no flow is in flight, and a panic undoes the deploy, so this step is
     what makes the upgrade safe. Stopping the drain in the same call lets flows start as soon
     as the new code is live; `drain::stop()` on its own calls off an upgrade.

  Each flow in flight has a storage record with its latest step's block height; a flow with no
  progress for `stale_after_blocks` (500 by default) is *stuck*, which almost always means a bug
  in near-flow or the contract. It no longer holds up `is_complete`, but `assert_drained` still
  refuses it: `drain::stuck(..)` lists such flows and `drain::abandon(id, ..)` releases one's
  locks and stops it for good.

  A deploy that skips this has only the schema hash to protect flows in flight. It covers each
  flow's own code and step, the `#[flow(..)]` arguments and near-flow's encoding; a change to
  them makes the flow's continuations fail (locks released, the caller sees a failure) instead
  of running different code. Each `.await` also mixes in the layout of what it carries
  (`MaxBorshSize::BORSH_LAYOUT`: field and variant names and types, in order), so a carried
  type whose derived encoding changed is refused too, before it is decoded (ADR 0006).
  Anything else outside the flow isn't detected. So a contract that deploys without
  `assert_drained` must bump `#[near_flow::flow(schema_version = N)]` whenever a change outside its
  flows (ADR 0005):
  - changes the encoding of a carried type that the layout doesn't see: a hand-written Borsh
    or `MaxBorshSize` impl, a dependency's type whose impl borsh-bounded writes (near-sdk's
    `AccountId`, `PublicKey` and the like, after a near-sdk upgrade), or a field's
    `serialize_with`;
  - changes the type of a `#[flow(unbounded)]` local, which has no layout;
  - changes what a carried value means without changing its type;
  - changes code that a flow runs before an `.await` and relies on after it.

  Bumping it rejects every continuation the impl block's flows wrote before. It is per impl
  block: a contract with several `#[flow]` blocks bumps each block whose flows the change
  affects.
- **Testing.** `FlowTester` (feature `tester`, for `[dev-dependencies]`) drives flows
  off-chain step by step: resolve calls, interleave transactions, simulate panics. Pending
  calls are read back from near-sdk's mocked receipts. `t.trace()` / `t.print_trace()`
  give a full off-chain trace, with call arguments, results and return values.

## Rules and limitations (v0.2)

- `.await` may appear in statements, `let` and `let ... else` initializers, `match`
  scrutinees, the tail expression, and inside the branches of a statement-level `if` /
  `match` / block (including `let x = if ..`), and in the body of a loop with
  `#[max_iterations(..)]`. Not in a loop's condition or iterable, closures, match guards,
  `let ... else` blocks, or on the right of `&&` / `||`.
- Locals that live across an `.await` must implement `BorshSerialize`, `BorshDeserialize` and
  `MaxBorshSize`, a bound on their encoded size, so that every `.await` checks at compile time
  that its continuation fits (16 KiB, with room reserved for trace labels and notes). Integers,
  `AccountId`, `NearToken`, `Gas`, `U128` and the like, tuples, arrays, `Option`, `Result`
  and call results have one; `Vec`, `String` and maps don't. Use `BoundedVec<T, N>`,
  `BoundedString<N>`, `BoundedBTreeMap<K, V, N>` or `BoundedBTreeSet<T, N>`, which encode
  exactly like the unbounded types and refuse more than `N` when decoded, so they work as
  method arguments too, or `#[derive(MaxBorshSize)]` (from the `borsh-bounded` crate) on your
  own types. A hand-written `MaxBorshSize` impl also gives `BORSH_LAYOUT`, built with
  `near_flow::layout(..)`, and changes it when its encoding changes. `#[flow(unbounded)]` on
  a parameter or `let` carries that local without a bound,
  at the risk of a continuation over the cap. `#[flow(trace_labels = 8, trace_notes = 4)]`
  set how many calls an `.await` labels and notes it carries. Borrows cannot cross an
  `.await`.
- Liveness is syntactic: a local is carried across an `.await` if its name is used
  afterwards before a `let` binds it again.
- Items a flow declares (`fn`, `struct`, `use`, ..) are visible in all of it, whichever block
  declares them: two of one name are a compile error.
- A receipt runs at most one flow: a flow's entry method called from code that already runs a
  flow (another flow's step, or a second call in one method) panics. To start a flow from a
  flow, `.await` a call to the contract's own account through an `#[near_flow::ext]`
  interface; put logic two flows share in a plain method, which costs no receipt (ADR 0008).
- In a statement with an `.await`, only the call builder may be evaluated before it (plus
  locals and literals the call builder doesn't name, whose value is then the same either
  side: the call is built first). `foo(a(), call.await)` and `foo(n, call(&mut n).await)` are
  rejected. Postfix operations on the result and the `let ... else` / `match` around it
  run at the start of the next step.
- After an `.await`, `self` is read from storage again, by the steps that use it only.
- Flows return JSON. The failure message for `Err(e)` uses `Display` if `E` implements it
  and `Debug` otherwise.
- Gas profiling measures each receipt as a whole: ADR 0002's regions inside a receipt, and the
  self-check comparing a composed bound with each observation, aren't implemented yet.
- Gas profiling measures what the tests exercise, gas settings included; use `reserve_gas` where
  tests can't see the worst case, and `#[flow(unprofiled)]` for flows they can't reach. Not
  covered by the budget: a size costlier per byte than the shapes near-flow measures (a
  hand-written `Serialize` or `BorshDeserialize`, a contract built with other settings than its
  examples, `opt-level = "z"` with LTO), the contract's state growing by more than a quarter
  while a flow is in flight, the arguments of calls built with near-sdk's builder, sizes
  measured only at what the tests use (a flow's parameters, decoded by its entry; its result,
  which the finalizers pass on; a forwarded call's result, which `__flow_wrap` passes on), a
  gas setting larger than any profiled test made it (it reverts its step), an unprofiled flow
  beyond the defaults or its declared `min_prepaid_gas`, and weights other than the default 1
  on calls a receipt makes beside one built with near-sdk's builder. After
  `cargo near-flow profile` creates a lockfile, run `cargo clean -p <contract>` once so
  that cargo rebuilds it whenever the lockfile changes.
- These ADR items are not implemented yet: `#[flow(stored)]`, `flow::signal`, and NEP-297
  events.
- Loop and `join_at_most` budgets cover their full bound. A `continue` that skips an iteration's
  `.await` runs the next iteration in the same receipt, which profiling measures only as far
  as the tests exercise it. A `join_at_most`'s calls share one bound: the most any of them used.
- `FlowTester` reverts the contract struct when a step panics or step 0 returns `Err`, but
  not raw storage writes made through near-sdk collections.
- `Continuation` carries a `flow` id, per-call result caps, and (with `trace`) the trace id
  and call labels, in addition to the ADR's fields. The flow id is allocated from a storage
  counter the first time a flow acquires a lock or awaits. The trace id is the entry
  receipt's random seed.

## Building and testing

```bash
cargo test
```

Contracts for the NEAR VM need `--cfg near` (near-sdk ≥ 5.2x) and MVP wasm:

```bash
RUSTFLAGS="--cfg near -C link-arg=-s -C target-cpu=mvp" cargo build --release --target wasm32-unknown-unknown -p near-flow-example-exchange
```

The sandbox tests build the contracts this way, download a sandbox node and run real
receipts:

```bash
cargo test -p near-flow-sandbox-tests
```

The sandbox node raises its open-file limit to 65535 at startup and fails if the
environment's hard limit is lower.
