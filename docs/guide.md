# Guide

What you can write in a flow, and the rules it follows. Gas has its own page,
[gas.md](gas.md), and so do [upgrades](upgrades.md), [testing](testing.md) and running a
contract in [production](production.md). The design
is in [ADR 0001](adr/0001-near-flow.md); how the macro and runtime work is in
[implementation.md](implementation.md).

## How a flow runs

Each `.await` is a receipt boundary. The macro splits the body into steps, carries the
locals that live across each `.await` in the callback arguments, and generates
`#[private]` `__flow_<name>_resume` / `__flow_<name>_finalize` methods. Compensation is
ordinary code in the branch that handles a call's result; there is no compensation
primitive.

The contract's ABI lists these two methods as `private`, but labels them `view`: near-sdk
labels every method without `self` so ([#96](https://github.com/encody/near-flow/issues/96),
[near-sdk-rs#1732](https://github.com/near/near-sdk-rs/issues/1732)). They run only as the
contract's own receipts; a call from anywhere else, view or not, fails.

**Receipt topology.** Each step schedules its own next call (a near-sdk `Promise` can't be
serialized and handed to another receipt): an awaiting step schedules the call, a resume
after it and a finalizer after that, and returns the finalizer. Finalizers nest; when the
flow ends they unwind one per block, passing a `FlowOutcome` up, and only the outermost
one (attached by the entry method) returns the value or schedules `__flow_reject`. A
finalizer that sees its resume step panic ends the flow and reports a failure.
`.forward()` after an `.await` goes through the contract-wide `__flow_wrap`.

## The API

- **Typed calls.** `#[near_flow::ext(ext_ft)]` replaces `#[ext_contract(ext_ft)]` and
  expands to it. `ext_ft::ext(..)` is near-sdk's untyped builder, unchanged;
  `ext_ft::ext_awaitable(account)` is the typed one, whose methods return `Call<R>`. Set
  `.deposit(..)`, `.reserve_gas(..)`, `.exact_gas(..)` and `.gas_weight(..)` after the method; they are applied with
  near-sdk's `with_*` setters, and arguments are encoded by near-sdk's generated method.
  Results decode as JSON unless the method has `#[result_serializer(borsh)]`.
  `near-flow-ext-nep` has these interfaces for NEAR's token standards
  (`ft::ext_ft_core`, `nft::ext_nft_core`, `mt::ext_mt_core`,
  `storage::ext_storage_management`, ..), with every argument and result bounded, and
  `near-flow-ext-mpc-signer` one for the MPC signer (`ext_mpc_signer`).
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
  **`join_all::<N, _>(calls).await`**, for a `BoundedVec<_, N>` of calls of one type, to a
  `BoundedVec<_, N>` of their results, in order, all in one step. The list's type holds the
  bound, so no call is ever dropped: map a bounded list with `BoundedVec::map`, convert any
  other with `try_into()` and handle one that's too long, or take the first `N` on purpose with
  `BoundedVec::truncating`. `N` is at least 1, `N` times the receipts per call is at most
  128, and the budget covers all `N` calls however many are sent. Write it in the `.await`
  itself, with `N` in the turbofish: the macro plans the budget before the compiler infers
  types, so it reads `N` there. [`portfolio`](../examples/portfolio) reads a balance from
  each of up to 16 tokens.
  **`return call.forward()`** is a tail call.
  **`call.detach()`** is fire-and-forget.
- **Calls that come back.** A call that can come back to its own call site, a flow
  awaiting itself or flows awaiting each other, reserves gas for how deep it goes with
  `.reserve_depth::<N>()`: see [Calls that come back](gas.md#calls-that-come-back). It sizes
  gas only: the flow's own base case ends the recursion, never running out of gas.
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
  in `join_all`.

  Stopping at a bound is silent, and a `for` loop drops what's past it (`drain(..)` empties
  its collection), so check the length first wherever dropping would be wrong. Reaching a
  bound appears in the trace (`loop at src/lib.rs:42 reached its bound (10)`, with the
  `trace` feature and in `FlowTester::trace`). It is only known after the step's code
  has run, so it is written in the next resume's first line, or by a `__flow_note` receipt
  when the flow ends there; its gas is in every build's budget, so tracing can't make a step
  fail. A bound of 0, written as `#[max_iterations(0)]` or as a constant that is 0, doesn't
  compile.
- **Compensation** goes in a `let ... else` or `match` directly on the `.await`, and
  commits with that step. A panic reverts only the step that panicked; the finalizer
  undoes nothing (after a successful transfer, the debit correctly stands).
- **Concurrency.** Between two steps, other transactions run, and `self` is read again
  after each `.await`. near-flow has no locks: before an `.await`, take what the flow
  works on out of shared state (debit the balance, remove the offer from the book) and
  carry it across in a local; put it back in the branch that handles a revert. Nothing
  else can reach state that isn't there. The `withdraw` in the [README](../README.md) and
  the [`swap`](../examples/swap) example work this way ([ADR 0009](adr/0009-no-locks.md)).
- **`Err`**: in step 0 it reverts the transaction (like near-sdk's `#[handle_result]`);
  in a later step the step commits (including any refund), then the flow fails through
  `__flow_reject`.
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
- **Plain methods.** Methods that aren't `async` are near-sdk methods, untouched, for
  anything that needs control of every receipt. An `ext` interface's `Call` converts into a
  `Promise` for them. Drains don't affect them.
- **Gas.** Every flow has a budget, measured by `cargo near-flow profile` into
  `flow-gas.lock` and checked by the entry before anything runs: see [gas.md](gas.md).
- **Upgrades.** Drain a contract's flows before deploying new code, or bump its schema
  version: see [upgrades.md](upgrades.md).
- **Testing.** `FlowTester` drives flows off-chain step by step; the sandbox tests run them
  on a real node: see [testing.md](testing.md).

## Rules and limitations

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
  interface; put logic two flows share in a plain method, which costs no receipt ([ADR 0008](adr/0008-a-receipt-runs-one-flow.md)).
- In a statement with an `.await`, only the call builder may be evaluated before it (plus
  locals and literals the call builder doesn't name, whose value is then the same either
  side: the call is built first). `foo(a(), call.await)` and `foo(n, call(&mut n).await)` are
  rejected. Postfix operations on the result and the `let ... else` / `match` around it
  run at the start of the next step.
- After an `.await`, `self` is read from storage again, by the steps that use it only.
- Flows return JSON. The failure message for `Err(e)` uses `Display` if `E` implements it
  and `Debug` otherwise.
- Gas profiling measures each receipt as a whole: [ADR 0002](adr/0002-gas-never-underestimates.md)'s regions inside a receipt, and the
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
  on calls a receipt makes beside one built with near-sdk's builder.
- These ADR items are not implemented yet: `#[flow(stored)]`, `flow::signal`, and NEP-297
  events.
- Loop and `join_all` budgets cover their full bound. A `continue` that skips an iteration's
  `.await` runs the next iteration in the same receipt, which profiling measures only as far
  as the tests exercise it. A `join_all`'s calls share one bound: the most any of them used.
- `Continuation` carries a `flow` id, per-call result caps, and (with `trace`) the trace id
  and call labels, in addition to the ADR's fields. The flow id is allocated from a storage
  counter the first time a flow awaits. The trace id is the entry
  receipt's random seed.
