# near-flow

`async`/`.await` cross-contract calls for NEAR contracts, as a companion crate to
[`near-sdk`](https://docs.rs/near-sdk). Design: [ADR 0001](docs/adr/0001-near-flow.md).

```rust
#[near_flow::ext(json)]
trait FungibleToken {
    #[payable]
    fn ft_transfer(&mut self, receiver_id: AccountId, amount: U128, memo: Option<String>);
}

#[near_flow::flows] // above #[near]
#[near]
impl Exchange {
    pub async fn withdraw(&mut self, token: AccountId, amount: U128) -> Result<U128, WithdrawError> {
        let user = env::predecessor_account_id();
        let _w = self.debit(&user, &token, amount.0)?;           // Guard<Withdrawal>: the refund is armed

        FungibleToken::at(&token)
            .ft_transfer(user, amount, None)
            .deposit(ONE_YOCTO)
            .await                                               // receipt boundary; `_w` travels with the flow
            .map_err(|Reverted| WithdrawError::TransferFailed)?; // reverted: `_w` is refunded automatically

        Ok(amount)                                               // kept: the tokens left
    }
}
```

Each `.await` is a receipt boundary. The macro splits the body into steps, carries the
locals that live across each `.await` in the callback arguments, and generates
`#[private]` `__flow_<name>_resume` / `__flow_<name>_finalize` methods. Every resume
step is followed by a finalizer, so a guard can never be left uncompensated.

## Crates

| Path | What |
| --- | --- |
| `near-flow` | Runtime: `Call<R>`, `join!`, `Reverted` / `Unreadable`, `Compensate` / `Guard<T>`, `Locks`, `FlowTester` |
| `near-flow-macros` | `#[flows]` (lowering) and `#[ext]` (typed interfaces) |
| `examples/exchange` | The ADR's withdrawal example, plus `join!`, locks, awaiting branches, `.forward()` |
| `examples/mock-ft`, `examples/probe` | Contracts for the sandbox tests |
| `examples/sandbox-tests` | End-to-end tests on a NEAR sandbox node |

## The API in brief

- **Calls.** An awaited `Call<T>` resolves to `CallResult<T> = Result<Result<T, Unreadable>, Reverted>`.
  The outer `Err` means the callee reverted; the inner `Err` means it committed but its
  result could not be read. A `Call<()>` ignores the returned bytes and resolves to
  `Result<(), Reverted>`. `?` therefore propagates only reverts; near-flow ships no
  `From<Unreadable>` impls.
- **`join!(a, b).await`** resolves to a tuple of per-call results. **`return call.forward()`**
  is a tail call. **`call.detach()`** is fire-and-forget.
- **Guards.** Implement `Compensate` once on a type; wrap a value with `.guard()`. A guard
  that is still live when the flow ends is kept on `Ok`, compensated on `Err` (same
  receipt) and compensated by the finalizer if a later step panics. `commit()` and
  `compensate(..)` resolve one explicitly.
- **Locks.** `Locks<K>::acquire` returns a `Guard<LockGuard<K>>`, released on every exit.
- **Testing.** `FlowTester` drives flows off-chain step by step: resolve calls, interleave
  transactions, simulate panics.

## Rules and limitations (v0.1)

- `.await` may appear in statements, `let` initializers, the tail expression, and inside
  the branches of a statement-level `if` / `match` / block (including `let x = if ..`).
  Not in loops, closures, match guards, or on the right of `&&` / `||`.
- Locals that live across an `.await` must implement `BorshSerialize` and
  `BorshDeserialize`. Borrows cannot cross an `.await`.
- Liveness is syntactic. A local is carried across an `.await` if it is used afterwards
  or its name starts with `_`. A guard that is not used after an `.await` must therefore
  be named `_x` (rustc's unused-variable lint suggests this anyway). A guard dropped
  mid-flow panics, which fails the step; the finalizer then compensates the guards that
  were carried into it.
- In a statement with an `.await`, the awaited call is built first. The rest of the
  statement runs after the `.await`, on a freshly loaded `self`.
- `self` is reloaded from storage after every `.await`.
- Flows return JSON. A flow that returns `Result<T, E>` reports `Err(e)` through
  `__flow_reject`, using `Display` if `E` implements it and `Debug` otherwise.
- `#[ext(borsh)]` interfaces emit the typed client only, not the near-sdk `ext_contract`
  module.
- These ADR items are not implemented yet: the gas lockfile and upfront budget check,
  legacy step layouts (`#[flow(legacy)]`), `#[flow(stored)]`, bounded loops,
  `flow::signal`, NEP-297 events, and `.returns()` on existing near-sdk ext promises.
  Schema hashes are emitted and checked. They cover the captured names and any spelled
  types, but not inferred types.
- `FlowTester` reverts the contract struct when a step panics, not raw storage writes made
  through near-sdk collections.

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
