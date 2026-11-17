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
        self.debit(&user, &token, amount.0)?;                    // the contract's own balance logic

        let Ok(()) = FungibleToken::at(&token)
            .ft_transfer(user.clone(), amount, None)
            .deposit(ONE_YOCTO)
            .await                                               // receipt boundary; user, token, amount travel with the flow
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
primitive. Every resume step is followed by a finalizer, so a panicking step always ends
the flow cleanly: its locks are released and the caller sees a failure.

## Crates

| Path | What |
| --- | --- |
| `near-flow` | Runtime: `Call<R>`, `join!`, `Reverted` / `Unreadable`, `Locks`, `FlowTester` |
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
- **Compensation** goes in a `let ... else` or `match` directly on the `.await`, and
  commits with that step. A panic reverts only the step that panicked; the finalizer
  undoes nothing (after a successful transfer, the debit correctly stands).
- **`Err`**: in step 0 it reverts the transaction (like near-sdk's `#[handle_result]`);
  in a later step the step commits (including any refund), then the flow fails through
  `__flow_reject`.
- **Locks.** `self.locks.acquire(&k)?` records the current flow as the holder. Locks are
  released when the flow ends (`Ok`, `Err` or a panic); `release(&k)` frees one early.
- **Testing.** `FlowTester` drives flows off-chain step by step: resolve calls, interleave
  transactions, simulate panics.

## Rules and limitations (v0.1)

- `.await` may appear in statements, `let` and `let ... else` initializers, `match`
  scrutinees, the tail expression, and inside the branches of a statement-level `if` / `match` / block (including `let x = if ..`).
  Not in loops, closures, match guards, `let ... else` blocks, or on the right of
  `&&` / `||`.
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
- `#[ext(borsh)]` interfaces emit the typed client only, not the near-sdk `ext_contract`
  module.
- These ADR items are not implemented yet: the gas lockfile and upfront budget check,
  legacy step layouts (`#[flow(legacy)]`), `#[flow(stored)]`, bounded loops,
  `flow::signal`, NEP-297 events, and `.returns()` on existing near-sdk ext promises.
  Schema hashes are emitted and checked. They cover the captured names and any spelled
  types, but not inferred types.
- `FlowTester` reverts the contract struct when a step panics or step 0 returns `Err`, but
  not raw storage writes made through near-sdk collections.
- `Continuation` carries a `flow` id in addition to the ADR's fields. It is allocated from
  a storage counter the first time a flow acquires a lock (0 otherwise).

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
