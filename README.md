# near-flow

`async`/`.await` cross-contract calls for NEAR contracts, as a companion crate to
[`near-sdk`](https://docs.rs/near-sdk). Design: [ADR 0001](docs/adr/0001-near-flow.md).

```rust
#[near_flow::ext(ext_ft)]                                // wraps near-sdk's #[ext_contract(ext_ft)]
trait FungibleToken {
    fn ft_transfer(&mut self, receiver_id: AccountId, amount: U128, memo: Option<String>);
    fn ft_balance_of(&self, account_id: AccountId) -> U128;
}

#[near_flow::flows] // above #[near]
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
| `near-flow` | Runtime: `Call<R>`, `join!`, `Reverted` / `Unreadable`, `Locks`, `FlowTester` |
| `near-flow-macros` | `#[flows]` (lowering) and `#[ext]` (typed interfaces) |
| `near-flow-profile` | The `flow-gas.lock` format, and `record` for sandbox tests (feature `sandbox`) |
| `cargo-near-flow` | `cargo near-flow profile`: measures flows' gas into `flow-gas.lock` |
| `examples/exchange` | The ADR's withdrawal example, plus `join!`, locks, awaiting branches, `.forward()` |
| `examples/mock-ft`, `examples/probe` | Contracts for the sandbox tests |
| `examples/sandbox-tests` | End-to-end tests on a NEAR sandbox node |

## The API in brief

- **Typed calls.** `#[near_flow::ext(ext_ft)]` replaces `#[ext_contract(ext_ft)]` and
  expands to it. `ext_ft::ext(..)` is near-sdk's untyped builder, unchanged;
  `ext_ft::ext_awaitable(account)` is the typed one, whose methods return `Call<R>`. Set
  `.deposit(..)`, `.gas(..)` and `.gas_weight(..)` after the method; they are applied with
  near-sdk's `with_*` setters, and arguments are encoded by near-sdk's generated method.
  Results decode as JSON unless the method has `#[result_serializer(borsh)]`.
- **Untyped promises** become awaitable at the end of the chain: `.returns::<R>()` (JSON),
  `.returns_borsh::<R>()` or `.returns_raw()`. `.raw()` on a typed call skips decoding.
  `Call<R>` converts back into a `Promise` / `PromiseOrValue<R>`.
- **Results.** Every awaited call resolves to `CallResult<T> =
  Result<Result<T, Unreadable>, Reverted>`, `T = ()` included (empty or `null` decodes to
  `()`, anything else is `Unreadable`). The outer `Err` means the callee reverted; decide
  compensation on that layer only, typically with `let Ok(_) = call.await else { .. }`.
  A bare `call.await?;` warns (`#[must_use]`); near-flow ships no `From<Unreadable>` impls.
- **Result length cap.** 16 KiB by default; override per contract
  (`#[flows(max_result_len = N)]`), per interface method (`#[max_result_len(N)]`) or per
  call (`.max_result_len(N)`). Longer results are `Unreadable::TooLong`.
- **`join!(a, b).await`** resolves to a tuple of per-call results. **`return call.forward()`**
  is a tail call (the flow's locks are released first). **`call.detach()`** is
  fire-and-forget.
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
- **Gas.** Every flow has a budget: the prepaid gas its most expensive path needs, finalizers
  included. The entry method checks it before step 0 runs, so an underfunded transaction
  fails at once. A flow whose budget exceeds the protocol's 1 PGas limit doesn't compile. Each resume step's
  static gas covers the rest of its path, and each awaited call gets at least its measured
  gas, plus NEP-264 weights for unused gas. The bounds come from `flow-gas.lock` beside the
  contract's `Cargo.toml`, and from the defaults in `near_flow::config` for steps it doesn't
  cover. With a lockfile present, a flow with uncovered steps gets a compile warning.

  `cargo near-flow profile [--check] [--margin <percent>] [-- <cargo test arguments>]` runs
  `cargo test` with profiling on and writes each profiled crate's lockfile: the worst gas
  observed per receipt, plus a margin (20% by default). `--check` writes nothing and fails
  if a measurement exceeds its bound, for CI. In this repository:
  `cargo run -p cargo-near-flow -- near-flow profile -- -p near-flow-sandbox-tests`. The sandbox tests must cooperate: build the
  contracts with `--features near-flow/profile` when `near_flow_profile::profiling()` is
  true, and pass every transaction result to `near_flow_profile::record` (see
  `examples/sandbox-tests`). The `profile` feature implies `trace`, so the bounds hold for
  traced deployments.
- **Testing.** `FlowTester` (feature `tester`, for `[dev-dependencies]`) drives flows
  off-chain step by step: resolve calls, interleave transactions, simulate panics. Pending
  calls are read back from near-sdk's mocked receipts. `t.trace()` / `t.print_trace()`
  give a full off-chain trace, with call arguments, results and return values.

## Rules and limitations (v0.2)

- `.await` may appear in statements, `let` and `let ... else` initializers, `match`
  scrutinees, the tail expression, and inside the branches of a statement-level `if` /
  `match` / block (including `let x = if ..`). Not in loops, closures, match guards,
  `let ... else` blocks, or on the right of `&&` / `||`.
- Locals that live across an `.await` must implement `BorshSerialize` and
  `BorshDeserialize`. Borrows cannot cross an `.await`.
- Liveness is syntactic: a local is carried across an `.await` if its name is used
  afterwards.
- In a statement with an `.await`, only the call builder may be evaluated before it (plus
  locals and literals, whose value is the same either side). `foo(a(), call.await)` is
  rejected. Postfix operations on the result and the `let ... else` / `match` around it
  run at the start of the next step.
- `self` is reloaded from storage after every `.await`.
- Flows return JSON. The failure message for `Err(e)` uses `Display` if `E` implements it
  and `Debug` otherwise.
- Gas profiling measures what the tests exercise: decoding a result at its full length
  cap, a `.forward()` from step 0, and calls whose static gas is set with `.gas(..)` above
  their measured bound aren't covered by the budget. Calls built on near-sdk's builder
  (`.returns::<R>()` and friends) keep the static gas set there. After
  `cargo near-flow profile` creates a lockfile, run `cargo clean -p <contract>` once so
  that cargo rebuilds it whenever the lockfile changes.
- These ADR items are not implemented yet: legacy step layouts (`#[flow(legacy)]`),
  recording deployed schema hashes, `#[flow(stored)]`, bounded loops, `flow::signal`, and
  NEP-297 events. Schema hashes are emitted and checked when a step resumes. They cover
  the captured names, any spelled types, and the `type_name` of every captured local and
  awaited call.
- `FlowTester` reverts the contract struct when a step panics or step 0 returns `Err`, but
  not raw storage writes made through near-sdk collections.
- `Continuation` carries a `flow` id, per-call result caps, and (with `trace`) the trace id
  and call labels, in addition to the ADR's fields. The flow id is allocated from a storage
  counter the first time a flow acquires a lock (0 otherwise). The trace id is the entry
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
